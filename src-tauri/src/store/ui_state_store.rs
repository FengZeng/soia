use crate::store::{json_io, playlist_store, storage_paths};
use log::info;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const STATE_FILE_NAME: &str = "state.json";
const LEGACY_STATE_FILE_NAME: &str = "ui_state.json";

fn ui_state_cache() -> &'static Mutex<Option<UiState>> {
    static UI_STATE_CACHE: OnceLock<Mutex<Option<UiState>>> = OnceLock::new();
    UI_STATE_CACHE.get_or_init(|| Mutex::new(None))
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
    #[serde(default)]
    pub active_panel: Option<String>,
    #[serde(default)]
    pub window_state: Option<ManualWindowState>,
    #[serde(default)]
    pub network: Option<NetworkState>,
    #[serde(default)]
    pub settings: Option<SettingsState>,
    #[serde(default)]
    pub remote_control_enabled: Option<bool>,
    #[serde(default)]
    pub cast_receiver_enabled: Option<bool>,
    #[serde(default)]
    pub cast_receiver_name: Option<String>,
    #[serde(default)]
    pub cast_receiver_udn: Option<String>,
    #[serde(default)]
    pub rendering: Option<RenderingState>,
    #[serde(default)]
    pub audio: Option<crate::audio_output::AudioSettings>,
    #[serde(default)]
    pub audio_effects: Option<AudioEffectsState>,
    #[serde(default)]
    pub playback_adjustments: Option<PlaybackAdjustmentsState>,
    #[serde(default)]
    pub playback: Option<PlaybackState>,
    #[serde(default)]
    pub subtitle_appearance: Option<SubtitleAppearanceState>,
    #[serde(default)]
    pub playlist: Option<Vec<PlaylistEntry>>,
    #[serde(default)]
    pub playlists: Option<Vec<Playlist>>,
    #[serde(default)]
    pub active_playlist_id: Option<String>,
    #[serde(default)]
    pub playlist_loop_mode: Option<String>,
    #[serde(default)]
    pub playlist_sort_mode: Option<String>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            active_panel: Some("home".into()),
            window_state: None,
            network: None,
            settings: None,
            remote_control_enabled: None,
            cast_receiver_enabled: None,
            cast_receiver_name: None,
            cast_receiver_udn: None,
            rendering: None,
            audio: None,
            audio_effects: None,
            playback_adjustments: None,
            playback: None,
            subtitle_appearance: None,
            playlist: None,
            playlists: None,
            active_playlist_id: None,
            playlist_loop_mode: None,
            playlist_sort_mode: None,
        }
    }
}

impl UiState {
    fn merge(self, incoming: UiState) -> UiState {
        UiState {
            active_panel: incoming.active_panel.or(self.active_panel),
            window_state: incoming.window_state.or(self.window_state),
            network: incoming.network.or(self.network),
            settings: incoming.settings.or(self.settings),
            remote_control_enabled: incoming.remote_control_enabled.or(self.remote_control_enabled),
            cast_receiver_enabled: incoming.cast_receiver_enabled.or(self.cast_receiver_enabled),
            cast_receiver_name: incoming.cast_receiver_name.or(self.cast_receiver_name),
            cast_receiver_udn: incoming.cast_receiver_udn.or(self.cast_receiver_udn),
            rendering: incoming.rendering.or(self.rendering),
            audio: incoming.audio.or(self.audio),
            audio_effects: match (self.audio_effects, incoming.audio_effects) {
                (Some(curr), Some(inc)) => Some(curr.merge(inc)),
                (None, inc) => inc,
                (curr, None) => curr,
            },
            playback_adjustments: match (self.playback_adjustments, incoming.playback_adjustments) {
                (Some(curr), Some(inc)) => Some(curr.merge(inc)),
                (None, inc) => inc,
                (curr, None) => curr,
            },
            playback: incoming.playback.or(self.playback),
            subtitle_appearance: incoming.subtitle_appearance.or(self.subtitle_appearance),
            playlist: incoming.playlist.or(self.playlist),
            playlists: incoming.playlists.or(self.playlists),
            active_playlist_id: incoming.active_playlist_id.or(self.active_playlist_id),
            playlist_loop_mode: incoming.playlist_loop_mode.or(self.playlist_loop_mode),
            playlist_sort_mode: incoming.playlist_sort_mode.or(self.playlist_sort_mode),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ManualWindowState {
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub scale_factor: Option<f64>,
    #[serde(default)]
    pub is_maximized: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackAdjustmentsState {
    #[serde(default)]
    pub global_color_adjustments_enabled: Option<bool>,
    #[serde(default)]
    pub global_color_adjustments: Option<ColorAdjustmentsState>,
    #[serde(default)]
    pub global_crop_zoom_enabled: Option<bool>,
    #[serde(default)]
    pub global_crop_zoom: Option<CropZoomState>,
}

impl PlaybackAdjustmentsState {
    fn merge(self, incoming: PlaybackAdjustmentsState) -> PlaybackAdjustmentsState {
        PlaybackAdjustmentsState {
            global_color_adjustments_enabled: incoming
                .global_color_adjustments_enabled
                .or(self.global_color_adjustments_enabled),
            global_color_adjustments: incoming
                .global_color_adjustments
                .or(self.global_color_adjustments),
            global_crop_zoom_enabled: incoming
                .global_crop_zoom_enabled
                .or(self.global_crop_zoom_enabled),
            global_crop_zoom: incoming
                .global_crop_zoom
                .or(self.global_crop_zoom),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct CropZoomState {
    #[serde(default)]
    pub zoom: Option<f64>,
    #[serde(default)]
    pub ratio: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackState {
    #[serde(default)]
    pub volume: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ColorAdjustmentsState {
    #[serde(default)]
    pub brightness: Option<f64>,
    #[serde(default)]
    pub contrast: Option<f64>,
    #[serde(default)]
    pub saturation: Option<f64>,
    #[serde(default)]
    pub gamma: Option<f64>,
    #[serde(default)]
    pub hue: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct AudioEffectsState {
    #[serde(default)]
    pub global_enabled: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub surround_depth: Option<f64>,
    #[serde(default)]
    pub ambience: Option<f64>,
    #[serde(default)]
    pub clarity: Option<f64>,
    #[serde(default)]
    pub bass_boost: Option<f64>,
    #[serde(default)]
    pub dynamic_boost: Option<f64>,
}

impl AudioEffectsState {
    fn merge(self, incoming: AudioEffectsState) -> AudioEffectsState {
        AudioEffectsState {
            global_enabled: incoming.global_enabled.or(self.global_enabled),
            enabled: incoming.enabled.or(self.enabled),
            preset: incoming.preset.or(self.preset),
            surround_depth: incoming.surround_depth.or(self.surround_depth),
            ambience: incoming.ambience.or(self.ambience),
            clarity: incoming.clarity.or(self.clarity),
            bass_boost: incoming.bass_boost.or(self.bass_boost),
            dynamic_boost: incoming.dynamic_boost.or(self.dynamic_boost),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleAppearanceState {
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub font_size: Option<f64>,
    #[serde(default)]
    pub font_color: Option<String>,
    #[serde(default)]
    pub primary_sub_pos: Option<f64>,
    #[serde(default)]
    pub secondary_sub_pos: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub entries: Vec<PlaylistEntry>,
    pub created_at: i64,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistEntry {
    pub path: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    pub added_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct NetworkState {
    #[serde(default)]
    pub selected_connection: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub sort_field: Option<String>,
    #[serde(default)]
    pub sort_direction: Option<String>,
    #[serde(default)]
    pub connection_sort_mode: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct SettingsState {
    #[serde(default)]
    pub groups: Option<Vec<SettingsGroup>>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct RenderingState {
    #[serde(default)]
    pub rendering_mode: Option<String>,
    #[serde(default)]
    pub selected_shader_files: Option<Vec<String>>,
    #[serde(default)]
    pub active_shader_files: Option<Vec<String>>,
    #[serde(default)]
    pub normal_active_shader_files: Option<Vec<String>>,
    #[serde(default, alias = "animeActiveShaderFiles")]
    pub anime_mode_active_shader_files: Option<Vec<String>>,
    #[serde(default, alias = "animeAutoShaderEnabled")]
    pub anime_mode_enabled: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct SettingsGroup {
    pub title: String,
    pub items: Vec<SettingsItem>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct SettingsItem {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uses_default: Option<bool>,
}

fn ui_state_file_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let data_dir = storage_paths::app_data_dir(app)?;
    Ok(data_dir.join(STATE_FILE_NAME))
}

fn legacy_ui_state_file_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let data_dir = storage_paths::app_data_dir(app)?;
    Ok(data_dir.join(LEGACY_STATE_FILE_NAME))
}

fn strip_playlist(state: &UiState) -> UiState {
    let mut stripped = state.clone();
    stripped.playlist = None;
    stripped.playlists = None;
    stripped.playlist_loop_mode = None;
    stripped.playlist_sort_mode = None;
    stripped
}

fn playlist_state_from_ui(state: &UiState) -> Option<playlist_store::PlaylistPersistenceState> {
    let has_playlist_domain = state.playlist.is_some()
        || state.playlists.is_some()
        || state.playlist_loop_mode.is_some()
        || state.playlist_sort_mode.is_some();
    if !has_playlist_domain {
        return None;
    }
    let mut playlists = state
        .playlists
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|playlist| playlist_store::PersistedPlaylist {
            id: playlist.id,
            name: playlist.name,
            entries: playlist
                .entries
                .into_iter()
                .map(|entry| playlist_store::PersistedPlaylistEntry {
                    path: entry.path,
                    title: entry.title,
                    artwork_ref: entry.icon_url,
                    added_at: entry.added_at,
                })
                .collect(),
            created_at: playlist.created_at,
        })
        .collect::<Vec<_>>();
    if let Some(entries) = &state.playlist {
        if !playlists.iter().any(|playlist| playlist.id == "default") {
            playlists.push(playlist_store::PersistedPlaylist {
                id: "default".to_string(),
                name: "Default Playlist".to_string(),
                entries: entries
                    .iter()
                    .map(|entry| playlist_store::PersistedPlaylistEntry {
                        path: entry.path.clone(),
                        title: entry.title.clone(),
                        artwork_ref: entry.icon_url.clone(),
                        added_at: entry.added_at,
                    })
                    .collect(),
                created_at: 0,
            });
        }
    }
    Some(playlist_store::PlaylistPersistenceState {
        playlists,
        playlist_loop_mode: state.playlist_loop_mode.clone(),
        playlist_sort_mode: state.playlist_sort_mode.clone(),
    })
}

fn load_state_from_disk(
    path: &Path,
    legacy_path: &Path,
    cache: &Option<UiState>,
) -> Result<UiState, String> {
    if let Some(state) = cache {
        return Ok(state.clone());
    }

    if path.try_exists().map_err(|error| error.to_string())? {
        info!("Loading UI state from {}", path.display());
        return json_io::read_json_or_default(path);
    }

    if legacy_path.try_exists().map_err(|error| error.to_string())? {
        info!("Loading UI state from {}", legacy_path.display());
        return json_io::read_json_or_default(legacy_path);
    }

    Ok(UiState::default())
}

fn load_state_with_migration(
    path: &Path,
    legacy_path: &Path,
    cache: &mut Option<UiState>,
    migrate: impl FnOnce(&playlist_store::PlaylistPersistenceState) -> Result<(), String>,
) -> Result<UiState, String> {
    let mut state = load_state_from_disk(path, legacy_path, cache)?;
    let needs_file_migration = !path.try_exists().map_err(|error| error.to_string())?
        && legacy_path.try_exists().map_err(|error| error.to_string())?;
    let mut imported_playlists = false;
    if let Some(legacy_playlist_state) = playlist_state_from_ui(&state) {
        migrate(&legacy_playlist_state)?;
        state = strip_playlist(&state);
        imported_playlists = true;
    }
    // Preserve both the disk source and the uncached state until SQLite import
    // and JSON replacement succeed, so failures can be retried in this process.
    if imported_playlists || needs_file_migration {
        json_io::write_json(path, &state)?;
    }
    *cache = Some(state.clone());
    Ok(state)
}

pub fn load_ui_state(app: &tauri::AppHandle) -> Result<UiState, String> {
    let path = ui_state_file_path(app)?;
    let legacy_path = legacy_ui_state_file_path(app)?;
    let mut cache = ui_state_cache().lock().map_err(|error| error.to_string())?;
    load_state_with_migration(&path, &legacy_path, &mut cache, |state| {
        playlist_store::migrate_legacy_state(app, state)
    })
}

fn stored_setting_value(state: &UiState, label: &str) -> Option<String> {
    state.settings.as_ref()?.groups.as_ref()?.iter()
        .flat_map(|group| &group.items)
        .find(|item| item.label == label)
        .map(|item| item.value.trim().to_string())
}

fn load_stored_setting_value(app: &tauri::AppHandle, label: &str) -> Result<Option<String>, String> {
    let path = ui_state_file_path(app)?;
    let legacy_path = legacy_ui_state_file_path(app)?;
    let cache = ui_state_cache().lock().map_err(|error| error.to_string())?;
    let state = load_state_from_disk(&path, &legacy_path, &cache)?;

    Ok(stored_setting_value(&state, label))
}

pub fn load_setting_value(app: &tauri::AppHandle, label: &str) -> Result<Option<String>, String> {
    Ok(load_stored_setting_value(app, label)?.filter(|value| !value.is_empty()))
}

pub(crate) fn load_ytdl_path(app: &tauri::AppHandle) -> Result<Option<String>, String> {
    load_setting_value(app, "SOIA_YTDL_PATH")
}

#[cfg(desktop)]
pub(crate) fn load_youtube_download_dir(app: &tauri::AppHandle) -> Result<Option<String>, String> {
    load_setting_value(app, "SOIA_YOUTUBE_DOWNLOAD_DIR")
}

const YTDL_COOKIES_FROM_BROWSER_LABEL: &str = "SOIA_YTDL_COOKIES_FROM_BROWSER";

pub fn load_ytdl_cookies_from_browser(app: &tauri::AppHandle) -> Option<String> {
    load_setting_value(app, YTDL_COOKIES_FROM_BROWSER_LABEL)
        .ok()
        .flatten()
        .filter(|v| v != "Off")
}

const YTDL_MAX_RESOLUTION_LABEL: &str = "SOIA_YTDL_MAX_RESOLUTION";

pub fn load_ytdl_max_height(app: &tauri::AppHandle) -> u32 {
    load_setting_value(app, YTDL_MAX_RESOLUTION_LABEL)
        .ok()
        .flatten()
        .and_then(|v| {
            v.trim_end_matches('p')
                .parse::<u32>()
                .ok()
                .filter(|&h| h > 0)
        })
        .unwrap_or(1080)
}

const YTDL_VIDEO_CODEC_LABEL: &str = "SOIA_YTDL_VIDEO_CODEC";

pub(crate) fn load_ytdl_video_codec(app: &tauri::AppHandle) -> crate::ytdlp::YtdlpVideoCodec {
    load_setting_value(app, YTDL_VIDEO_CODEC_LABEL)
        .ok()
        .flatten()
        .map(|value| crate::ytdlp::YtdlpVideoCodec::from_setting(&value))
        .unwrap_or_default()
}

pub fn save_ui_state(app: &tauri::AppHandle, state: UiState) -> Result<(), String> {
    let path = ui_state_file_path(app)?;
    let legacy_path = legacy_ui_state_file_path(app)?;
    let mut cache = ui_state_cache().lock().map_err(|error| error.to_string())?;
    let state = strip_playlist(&state);
    let existing = load_state_with_migration(&path, &legacy_path, &mut cache, |state| {
        playlist_store::migrate_legacy_state(app, state)
    })?;
    let merged = existing.merge(state);
    if let Err(error) = json_io::write_json(&path, &merged) {
        // A directory sync can fail after replacement; reload from disk rather
        // than allowing a later patch to merge against a stale cached value.
        *cache = None;
        return Err(error);
    }
    *cache = Some(merged);
    Ok(())
}

pub fn save_audio_settings(
    app: &tauri::AppHandle,
    settings: crate::audio_output::AudioSettings,
) -> Result<(), String> {
    save_ui_state(
        app,
        UiState {
            active_panel: None,
            audio: Some(settings.normalized()),
            ..UiState::default()
        },
    )
}

pub fn reset_ui_state(app: &tauri::AppHandle) -> Result<(), String> {
    let path = ui_state_file_path(app)?;
    let legacy_path = legacy_ui_state_file_path(app)?;
    let mut cache = ui_state_cache().lock().map_err(|error| error.to_string())?;

    if path.exists() {
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    if legacy_path.exists() {
        fs::remove_file(&legacy_path).map_err(|e| e.to_string())?;
    }

    *cache = Some(UiState::default());
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("soia-ui-state-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn state_with_legacy_playlist() -> UiState {
        serde_json::from_value(serde_json::json!({
            "activePanel": "network",
            "settings": { "groups": [{
                "title": "General",
                "items": [{ "label": "SOIA_LOG_LEVEL", "value": "Debug" }],
            }] },
            "playlists": [{
                "id": "legacy-list",
                "name": "Saved videos",
                "entries": [{ "path": "/video.mp4", "addedAt": 123 }],
                "createdAt": 100,
            }],
        })).unwrap()
    }

    #[test]
    fn cast_receiver_preferences_survive_unrelated_saves_and_disk_reload() {
        let directory = TestDirectory::new();
        let path = directory.0.join(STATE_FILE_NAME);
        let legacy_path = directory.0.join(LEGACY_STATE_FILE_NAME);
        let state = UiState {
            cast_receiver_enabled: Some(true),
            cast_receiver_udn: Some("uuid:73a87dfd-8991-47a8-befb-af8699347a1b".into()),
            cast_receiver_name: Some("Living room".into()),
            ..UiState::default()
        };
        let disabled = state.clone().merge(UiState {
            cast_receiver_enabled: Some(false),
            ..UiState::default()
        }).merge(UiState::default());
        json_io::write_json(&path, &disabled).unwrap();
        let reloaded = load_state_from_disk(&path, &legacy_path, &None).unwrap();
        assert_eq!(reloaded.cast_receiver_enabled, Some(false));
        assert_eq!(reloaded.cast_receiver_name, state.cast_receiver_name);
        assert_eq!(reloaded.cast_receiver_udn, state.cast_receiver_udn);
    }

    #[test]
    fn cleared_ytdlp_path_remains_distinct_from_unset_after_reloading_settings() {
        let directory = TestDirectory::new();
        let path = directory.0.join(STATE_FILE_NAME);
        let legacy_path = directory.0.join(LEGACY_STATE_FILE_NAME);
        let state: UiState = serde_json::from_value(serde_json::json!({
            "settings": { "groups": [{
                "title": "Tools",
                "items": [{ "label": "SOIA_YTDL_PATH", "value": "  " }],
            }] },
        })).unwrap();
        json_io::write_json(&path, &state).unwrap();

        let reloaded = load_state_from_disk(&path, &legacy_path, &None).unwrap();
        assert_eq!(stored_setting_value(&reloaded, "SOIA_YTDL_PATH"), Some(String::new()));
        assert!(stored_setting_value(&UiState::default(), "SOIA_YTDL_PATH").is_none());
    }

    #[test]
    fn setting_reads_and_failed_imports_preserve_legacy_playlist_for_retry() {
        let directory = TestDirectory::new();
        let path = directory.0.join(STATE_FILE_NAME);
        let legacy_path = directory.0.join(LEGACY_STATE_FILE_NAME);
        json_io::write_json(&legacy_path, &state_with_legacy_playlist()).unwrap();
        let original = fs::read(&legacy_path).unwrap();
        let mut cache = None;

        // Settings can be read before load_ui_state during startup. This must
        // not create a stripped state.json or cache away the migration source.
        let settings_read = load_state_from_disk(&path, &legacy_path, &cache).unwrap();
        assert!(settings_read.settings.is_some());
        assert!(!path.exists());
        assert!(cache.is_none());

        let failed = load_state_with_migration(&path, &legacy_path, &mut cache, |_| {
            Err("injected database failure".into())
        });
        assert!(failed.is_err());
        assert!(cache.is_none());
        assert!(!path.exists());
        assert_eq!(fs::read(&legacy_path).unwrap(), original);

        let restored = load_state_with_migration(&path, &legacy_path, &mut cache, |state| {
            assert_eq!(state.playlists.len(), 1);
            assert_eq!(state.playlists[0].id, "legacy-list");
            assert_eq!(state.playlists[0].entries[0].path, "/video.mp4");
            Ok(())
        }).unwrap();
        assert!(restored.playlists.is_none());
        assert_eq!(restored.active_panel.as_deref(), Some("network"));
        assert!(cache.as_ref().unwrap().playlists.is_none());
        let persisted: UiState = json_io::read_json_or_default(&path).unwrap();
        assert!(persisted.playlists.is_none());
        assert!(persisted.settings.is_some());
        assert_eq!(fs::read(&legacy_path).unwrap(), original);
    }

    #[test]
    fn failed_import_from_current_file_can_retry_after_restart() {
        let directory = TestDirectory::new();
        let path = directory.0.join(STATE_FILE_NAME);
        let legacy_path = directory.0.join(LEGACY_STATE_FILE_NAME);
        json_io::write_json(&path, &state_with_legacy_playlist()).unwrap();
        let original = fs::read(&path).unwrap();

        let result = load_state_with_migration(&path, &legacy_path, &mut None, |_| {
            Err("injected database failure".into())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), original);

        let mut restarted_cache = None;
        load_state_with_migration(&path, &legacy_path, &mut restarted_cache, |state| {
            assert_eq!(state.playlists[0].name, "Saved videos");
            Ok(())
        }).unwrap();
        let persisted: UiState = json_io::read_json_or_default(&path).unwrap();
        assert!(persisted.playlists.is_none());
    }

    #[test]
    fn failed_json_replacement_keeps_migration_source_uncached() {
        let directory = TestDirectory::new();
        let path = directory.0.join(STATE_FILE_NAME);
        let legacy_path = directory.0.join(LEGACY_STATE_FILE_NAME);
        json_io::write_json(&legacy_path, &state_with_legacy_playlist()).unwrap();
        let original = fs::read(&legacy_path).unwrap();
        let mut cache = None;

        let result = load_state_with_migration(&path, &legacy_path, &mut cache, |_| {
            fs::create_dir(&path).unwrap();
            Ok(())
        });
        assert!(result.is_err());
        assert!(cache.is_none());
        assert_eq!(fs::read(&legacy_path).unwrap(), original);

        fs::remove_dir(&path).unwrap();
        load_state_with_migration(&path, &legacy_path, &mut cache, |state| {
            assert_eq!(state.playlists[0].entries.len(), 1);
            Ok(())
        }).unwrap();
        assert!(cache.as_ref().unwrap().playlists.is_none());
    }

    #[test]
    fn window_scale_factor_is_optional_and_survives_ui_state_merges() {
        let legacy: UiState = serde_json::from_value(serde_json::json!({
            "windowState": { "x": -960, "y": 120 }
        })).unwrap();
        assert_eq!(legacy.window_state.unwrap().scale_factor, None);

        let state: UiState = serde_json::from_value(serde_json::json!({
            "windowState": { "x": -1440, "y": 180, "scaleFactor": 1.5 }
        })).unwrap();
        let patch: UiState = serde_json::from_value(serde_json::json!({
            "activePanel": "network"
        })).unwrap();
        let saved = serde_json::to_value(state.merge(patch)).unwrap();
        assert_eq!(saved["activePanel"], "network");
        assert_eq!(saved["windowState"]["x"], -1440);
        assert_eq!(saved["windowState"]["y"], 180);
        assert_eq!(saved["windowState"]["scaleFactor"], 1.5);
    }

    #[test]
    fn settings_default_marker_survives_json_round_trip() {
        for uses_default in [true, false] {
            let json = serde_json::json!({
                "label": "DELAY_SLIDER_MAX_SECONDS",
                "value": "90",
                "usesDefault": uses_default,
            });
            let item: SettingsItem = serde_json::from_value(json.clone()).expect("deserialize setting");
            assert_eq!(item.uses_default, Some(uses_default));
            assert_eq!(serde_json::to_value(item).expect("serialize setting"), json);
        }
    }

    #[test]
    fn legacy_settings_remain_valid_without_default_marker() {
        let json = serde_json::json!({ "label": "DELAY_SLIDER_MAX", "value": "120" });
        let item: SettingsItem = serde_json::from_value(json.clone()).expect("deserialize legacy setting");
        assert_eq!(item.uses_default, None);
        assert_eq!(serde_json::to_value(item).expect("serialize legacy setting"), json);
    }

    #[test]
    fn playlist_entry_title_survives_ui_state_json_round_trip() {
        let state = UiState {
            playlists: Some(vec![Playlist {
                id: "pl_1".to_string(),
                name: "IPTV".to_string(),
                entries: vec![PlaylistEntry {
                    path: "https://example.test/live.m3u8".to_string(),
                    title: Some("News Channel".to_string()),
                    icon_url: None,
                    added_at: 123,
                }],
                created_at: 100,
            }]),
            ..UiState::default()
        };

        let json = serde_json::to_string(&state).expect("serialize ui state");
        let restored: UiState = serde_json::from_str(&json).expect("deserialize ui state");

        let title = restored
            .playlists
            .expect("playlists")
            .remove(0)
            .entries
            .remove(0)
            .title;
        assert_eq!(title.as_deref(), Some("News Channel"));
    }

    #[test]
    fn audio_settings_survive_ui_state_json_round_trip() {
        let state = UiState {
            audio: Some(crate::audio_output::AudioSettings {
                mode: crate::audio_output::AudioMode::Passthrough,
                ..crate::audio_output::AudioSettings::default()
            }),
            ..UiState::default()
        };

        let json = serde_json::to_string(&state).expect("serialize ui state");
        let restored: UiState = serde_json::from_str(&json).expect("deserialize ui state");

        assert!(restored
            .audio
            .expect("audio settings")
            .passthrough_enabled());
    }

    #[test]
    fn audio_effects_survive_ui_state_json_round_trip() {
        let state = UiState {
            audio_effects: Some(AudioEffectsState {
                global_enabled: Some(true),
                enabled: Some(true),
                preset: Some("movies".to_string()),
                surround_depth: Some(28.0),
                ambience: Some(16.0),
                clarity: Some(45.0),
                bass_boost: Some(35.0),
                dynamic_boost: Some(45.0),
            }),
            ..UiState::default()
        };

        let json = serde_json::to_string(&state).expect("serialize ui state");
        let restored: UiState = serde_json::from_str(&json).expect("deserialize ui state");
        let effects = restored.audio_effects.expect("audio effects");

        assert_eq!(effects.global_enabled, Some(true));
        assert_eq!(effects.preset.as_deref(), Some("movies"));
        assert_eq!(effects.dynamic_boost, Some(45.0));
    }

    #[test]
    fn playlist_entry_title_defaults_for_legacy_ui_state_json() {
        let json = r#"{
            "playlists": [{
                "id": "pl_1",
                "name": "Legacy",
                "entries": [{
                    "path": "/media/legacy.mp4",
                    "addedAt": 123
                }],
                "createdAt": 100
            }]
        }"#;

        let restored: UiState = serde_json::from_str(json).expect("deserialize ui state");
        let title = restored
            .playlists
            .expect("playlists")
            .remove(0)
            .entries
            .remove(0)
            .title;
        assert_eq!(title, None);
    }
}
