use std::collections::HashSet;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use tauri::AppHandle;

use super::{destination, is_media_name};
use crate::store::{media_db, youtube_downloads::{self, IndexedDownload}};

#[derive(serde::Serialize)]
pub(crate) struct Preview {
    removable: usize,
    shared: usize,
    unavailable: usize,
    bytes: u64,
    token: String,
}

pub(crate) struct DeletionPlan {
    db: Connection,
    playlist_id: String,
    files: Vec<IndexedDownload>,
    preview: Preview,
}

fn inspect(entry: &IndexedDownload) -> Option<(String, u64)> {
    let id = &entry.video_id;
    let path = &entry.path;
    if id.len() != 11 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        || !path.is_absolute() || !is_media_name(path, id)
    {
        return None;
    }
    destination::check_directory(path.parent()?).ok()?;
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return None;
    }
    let stamp = youtube_downloads::file_stamp(&metadata)?;
    if entry.stamp.as_ref().is_some_and(|saved| saved != &stamp) {
        return None;
    }
    Some((stamp, metadata.len()))
}

fn local_path(value: String) -> Option<PathBuf> {
    let path = PathBuf::from(&value);
    if path.is_absolute() {
        return Some(path);
    }
    url::Url::parse(&value).ok()?.to_file_path().ok()
}

impl DeletionPlan {
    fn read(db: Connection, playlist_id: String) -> Result<Self, String> {
        let entries = youtube_downloads::for_playlist(&db, &playlist_id)?;
        let mut shared = 0;
        let mut unavailable = 0;
        let mut bytes = 0;
        let mut files = Vec::new();
        // Compare explicit local references as well as other playlists' download records.
        // Never enumerate the destination directory or infer ownership from its name.
        let mut protected = HashSet::new();
        if !entries.is_empty() {
            for path in youtube_downloads::other_paths(&db, &playlist_id)?.into_iter().filter_map(local_path) {
                if let Ok(resolved) = path.canonicalize() {
                    protected.insert(resolved);
                }
                protected.insert(path);
            }
        }

        // Entries are sorted by video id. The token binds the checkbox to precisely the
        // files previewed, including when another download finishes during confirmation.
        let mut hasher = DefaultHasher::new();
        playlist_id.hash(&mut hasher);
        for mut entry in entries {
            let Some((stamp, size)) = inspect(&entry) else {
                unavailable += 1;
                continue;
            };
            let Ok(resolved) = entry.path.canonicalize() else {
                unavailable += 1;
                continue;
            };
            if protected.contains(&entry.path) || protected.contains(&resolved) {
                shared += 1;
                continue;
            }
            bytes += size;
            entry.path.hash(&mut hasher);
            stamp.hash(&mut hasher);
            entry.stamp = Some(stamp);
            files.push(entry);
        }
        let token = format!("{:016x}", hasher.finish());
        let preview = Preview { removable: files.len(), shared, unavailable, bytes, token };
        Ok(Self { db, playlist_id, files, preview })
    }

    pub(crate) fn confirmed(db: Connection, playlist_id: String, token: &str) -> Result<Self, String> {
        let plan = Self::read(db, playlist_id)?;
        if plan.files.is_empty() || plan.preview.token != token {
            return Err("The downloaded files changed. Please confirm again.".to_string());
        }
        Ok(plan)
    }

    // Called only after the playlist transaction commits. Keep failed downloads
    // indexed for playback and never fall back to permanent deletion.
    fn execute(self, mut move_file: impl FnMut(&Path) -> bool) -> usize {
        let mut failed = 0;
        for entry in self.files {
            if inspect(&entry).is_none() || !move_file(&entry.path) {
                failed += 1;
                continue;
            }
            if let Err(error) = youtube_downloads::forget(&self.db, &self.playlist_id, &entry) {
                log::warn!("Could not clear a trashed download from the index: {error}");
            }
        }
        failed
    }

    pub(crate) fn move_to_trash(self) -> usize {
        let context = trash::TrashContext::default();
        #[cfg(target_os = "macos")]
        let context = {
            use trash::macos::{DeleteMethod, TrashContextExtMacos};
            let mut context = context;
            context.set_delete_method(DeleteMethod::NsFileManager);
            context
        };
        self.execute(|path| context.delete(path).is_ok())
    }
}

#[tauri::command]
pub(crate) async fn preview_playlist_deletion(app: AppHandle, playlist_id: String) -> Result<Preview, String> {
    tauri::async_runtime::spawn_blocking(move || {
        DeletionPlan::read(media_db::open_db(&app)?, playlist_id).map(|plan| plan.preview)
    }).await.map_err(|error| error.to_string())?
}

#[cfg(test)]
mod tests;
