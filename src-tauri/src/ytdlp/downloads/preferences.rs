use std::path::PathBuf;
use tauri::{AppHandle, Manager, Webview};

use super::destination;
use crate::store::{media_db, ui_state_store};
use crate::store::youtube_downloads::{self, PlaylistDownloadSettings};
use crate::ytdlp::{settings, YtdlpFormatSettings, YtdlpVideoCodec};

#[derive(serde::Serialize)]
pub(crate) struct DownloadPreferences {
    settings: PlaylistDownloadSettings,
    defaults: PlaylistDownloadSettings,
}

// Each job owns a snapshot of its destination and format until the queue releases it.
pub(super) struct DownloadJob {
    pub(super) playlist_id: String,
    pub(super) directory: PathBuf,
    pub(super) custom_directory: bool,
    pub(super) format: YtdlpFormatSettings,
}

impl tauri::Resource for DownloadJob {}

impl DownloadJob {
    pub(super) fn resolve(
        playlist_id: String,
        overrides: PlaylistDownloadSettings,
        default_directory: impl FnOnce() -> Result<PathBuf, String>,
        mut format: YtdlpFormatSettings,
    ) -> Result<Self, String> {
        let custom_directory = overrides.directory.is_some();
        let directory = match overrides.directory {
            Some(path) => PathBuf::from(path),
            None => default_directory()?,
        };
        if let Some(height) = overrides.max_height {
            format.max_height = height;
        }
        if let Some(codec) = overrides.video_codec {
            format.video_codec = YtdlpVideoCodec::from_setting(&codec);
        }
        Ok(Self { playlist_id, directory, custom_directory, format })
    }

    pub(super) fn format_key(&self) -> String {
        format!("{}:{}", self.format.max_height, self.format.video_codec.setting_value())
    }
}

fn default_directory(app: &AppHandle, playlist_name: &str) -> Result<PathBuf, String> {
    let root = match ui_state_store::load_youtube_download_dir(app)? {
        Some(value) => PathBuf::from(value),
        None => app.path().download_dir()
            .or_else(|_| app.path().home_dir().map(|home| home.join("Downloads")))
            .map_err(|_| "Could not locate Downloads. Choose a folder in Settings > Tools.".to_string())?,
    };
    if !root.is_absolute() {
        return Err("Choose an absolute download folder in Settings > Tools.".to_string());
    }
    Ok(root.join(destination::playlist_folder_name(playlist_name)))
}

fn load(app: &AppHandle, playlist_id: &str) -> Result<PlaylistDownloadSettings, String> {
    youtube_downloads::load_settings(&media_db::open_db(app)?, playlist_id)
}

#[tauri::command]
pub(crate) async fn get_playlist_download_settings(
    app: AppHandle,
    playlist_id: String,
    playlist_name: String,
) -> Result<DownloadPreferences, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let format = settings::resolve(&app).format;
        let directory = default_directory(&app, &playlist_name)?;
        Ok(DownloadPreferences {
            settings: load(&app, &playlist_id)?,
            defaults: PlaylistDownloadSettings {
                directory: Some(directory.to_string_lossy().into_owned()),
                max_height: Some(format.max_height),
                video_codec: Some(format.video_codec.setting_value().to_owned()),
            },
        })
    }).await.map_err(|error| error.to_string())?
}

#[tauri::command]
pub(crate) async fn save_playlist_download_settings(
    app: AppHandle,
    playlist_id: String,
    settings: PlaylistDownloadSettings,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        youtube_downloads::save_settings(&media_db::open_db(&app)?, &playlist_id, &settings)
    }).await.map_err(|error| error.to_string())?
}

#[tauri::command]
pub(crate) fn capture_youtube_download_settings(
    webview: Webview,
    playlist_id: String,
    playlist_name: String,
) -> Result<tauri::ResourceId, String> {
    let app = webview.app_handle();
    let overrides = load(app, &playlist_id)?;
    let job = DownloadJob::resolve(
        playlist_id, overrides, || default_directory(app, &playlist_name), settings::resolve(app).format,
    )?;
    Ok(webview.resources_table().add(job))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_fields_inherit_independently_and_auto_is_an_explicit_choice() {
        let global = YtdlpFormatSettings { max_height: 2160, video_codec: YtdlpVideoCodec::H264 };
        let resolve = |max_height, video_codec: Option<&str>| {
            let settings = PlaylistDownloadSettings {
                directory: None,
                max_height,
                video_codec: video_codec.map(str::to_owned),
            };
            DownloadJob::resolve(
                "one".into(), settings, || Ok(std::env::temp_dir().join("Music")), global.clone(),
            ).unwrap()
        };
        assert_eq!(resolve(Some(480), None).format_key(), "480:H.264");
        assert_eq!(resolve(None, Some("AV1")).format_key(), "2160:AV1");
        assert_eq!(resolve(None, Some("Auto")).format_key(), "2160:Auto");
        assert_eq!(resolve(None, None).format_key(), "2160:H.264");
    }
}
