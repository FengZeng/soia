use std::collections::HashMap;
use std::path::PathBuf;
use tauri::{ipc::Channel, AppHandle};
#[cfg(desktop)]
use tauri::Manager;

#[cfg(desktop)]
pub(crate) mod deletion;
#[cfg(desktop)]
mod destination;
#[cfg(desktop)]
pub(crate) mod preferences;
#[cfg(desktop)]
mod process;
mod progress;

use progress::YoutubeDownloadProgress;

// Serialize preparation and publication with playlist deletion, but never hold this during yt-dlp.
#[cfg(desktop)]
pub(crate) static DOWNLOAD_FILES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(desktop)]
pub(crate) fn cancel_playlist(playlist_id: &str) {
    desktop::cancel_active_download(Some(playlist_id));
}

#[cfg(desktop)]
pub(crate) fn reclaim_staging_on_startup(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(error) = desktop::reclaim_staging(&app) {
            log::warn!("Could not clean interrupted video downloads: {error}");
        }
    });
}

#[cfg(desktop)]
pub(crate) fn shutdown() {
    desktop::shutdown();
}

pub(crate) async fn find(
    app: &AppHandle,
    url: &str,
    playlist_id: Option<String>,
) -> Result<Option<PathBuf>, String> {
    #[cfg(desktop)]
    if let Some(id) = desktop::video_id(url) {
        let app = app.clone();
        return tauri::async_runtime::spawn_blocking(move || {
            desktop::Downloads::open(&app)?.readable(&id, playlist_id.as_deref())
        }).await.map_err(|error| error.to_string())?;
    }
    #[cfg(not(desktop))]
    let _ = (app, url, playlist_id);
    Ok(None)
}

// Casting reopens the path later, so it needs a persistent identity to recheck.
pub(crate) async fn find_verified(
    app: &AppHandle,
    url: &str,
) -> Result<Option<(PathBuf, String)>, String> {
    #[cfg(desktop)]
    if let Some(id) = desktop::video_id(url) {
        let app = app.clone();
        return tauri::async_runtime::spawn_blocking(move || {
            desktop::Downloads::open(&app)?.verified(&id, None)
        }).await.map_err(|error| error.to_string())?;
    }
    #[cfg(not(desktop))]
    let _ = (app, url);
    Ok(None)
}

#[tauri::command]
pub(crate) async fn get_youtube_downloads(
    app: AppHandle,
    playlist_id: String,
    urls: Vec<String>,
) -> Result<HashMap<String, PathBuf>, String> {
    #[cfg(desktop)]
    return tauri::async_runtime::spawn_blocking(move || {
        let index = desktop::Downloads::open(&app)?;
        let mut downloads = HashMap::new();
        for url in urls {
            let Some(id) = desktop::video_id(&url) else { continue; };
            if let Some(path) = index.lookup(&id, Some(&playlist_id))? {
                downloads.insert(url, path);
            }
        }
        Ok(downloads)
    }).await.map_err(|error| error.to_string())?;
    #[cfg(not(desktop))]
    {
        let _ = (app, playlist_id, urls);
        Ok(HashMap::new())
    }
}

#[tauri::command]
pub(crate) async fn download_youtube_video(
    webview: tauri::Webview,
    url: String,
    download_settings_id: tauri::ResourceId,
    on_progress: Channel<YoutubeDownloadProgress>,
) -> Result<PathBuf, String> {
    #[cfg(desktop)]
    {
        let job = webview.resources_table().get::<preferences::DownloadJob>(download_settings_id)
            .map_err(|_| "The download settings are no longer available. Try again.".to_string())?;
        desktop::download(webview.app_handle(), &url, job, on_progress).await
    }

    #[cfg(not(desktop))]
    {
        let _ = (webview, url, download_settings_id, on_progress);
        Err("Video downloads are available on desktop.".to_string())
    }
}

#[tauri::command]
pub(crate) async fn reveal_youtube_download(
    app: AppHandle,
    url: String,
    playlist_id: String,
) -> Result<(), String> {
    let path = find(&app, &url, Some(playlist_id)).await?
        .ok_or_else(|| "The downloaded video could not be found.".to_string())?;
    tauri_plugin_opener::reveal_item_in_dir(path).map_err(|error| error.to_string())
}

#[cfg(desktop)]
mod desktop {
    use std::fs::{self, File, OpenOptions, TryLockError};
    use std::io::{self, ErrorKind};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tauri::{ipc::Channel, AppHandle};
    use tokio::sync::watch;

    use super::super::{
        configured_binary, executable, format_failure_message, redact_error_for_log,
        run_with_cookie_retry, settings, ytdlp_command, YoutubePage,
    };

    use super::process::{download_file, DOWNLOAD_CANCELLED};
    use super::progress::{enable_progress, YoutubeDownloadProgress};
    use super::destination;
    use super::preferences::DownloadJob;
    use crate::playback_source::bilibili;
    use crate::store::{json_io, media_db, youtube_downloads::{self, IndexedDownload}};

    const STAGING_PREFIX: &str = "download-";
    const LEASE_FILE: &str = ".lease";
    const WORKSPACE_PARENT: &str = "workspace.json";
    static DOWNLOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
    static ACTIVE_DOWNLOAD: Mutex<Option<(String, watch::Sender<bool>)>> = Mutex::new(None);

    // DOWNLOAD_LOCK ensures there is only one registration, including during cookie retries.
    struct ActiveDownload {
        cancelled: watch::Receiver<bool>,
    }

    impl ActiveDownload {
        fn start(playlist_id: &str) -> Result<Self, String> {
            let mut active = ACTIVE_DOWNLOAD.lock().unwrap_or_else(|error| error.into_inner());
            if SHUTTING_DOWN.load(Ordering::Relaxed) {
                return Err(DOWNLOAD_CANCELLED.to_string());
            }
            let (cancel, cancelled) = watch::channel(false);
            *active = Some((playlist_id.to_string(), cancel));
            Ok(Self { cancelled })
        }
    }

    impl Drop for ActiveDownload {
        fn drop(&mut self) {
            *ACTIVE_DOWNLOAD.lock().unwrap_or_else(|error| error.into_inner()) = None;
        }
    }

    pub(super) fn cancel_active_download(playlist_id: Option<&str>) {
        let active = ACTIVE_DOWNLOAD.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((id, cancel)) = active.as_ref() {
            if playlist_id.is_none_or(|requested| requested == id) {
                cancel.send_replace(true);
            }
        }
    }

    pub(super) fn shutdown() {
        if SHUTTING_DOWN.swap(true, Ordering::Relaxed) {
            return;
        }
        cancel_active_download(None);
        if DOWNLOAD_LOCK.try_lock().is_ok() {
            return;
        }
        // Wait for the downloader to stop and drop its staging directory before Tauri exits.
        tauri::async_runtime::block_on(async {
            if tokio::time::timeout(Duration::from_secs(3), DOWNLOAD_LOCK.lock()).await.is_err() {
                log::warn!("Timed out stopping the video download during application exit");
            }
        });
    }

    fn is_youtube_id(id: &str) -> bool {
        id.len() == 11 && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    }

    // The same ID keys the index and the filename suffix. Keep existing YouTube
    // IDs unchanged and include the part number even for Bilibili's first part.
    pub(super) fn video_id(source: &str) -> Option<String> {
        match YoutubePage::parse(source) {
            Some(YoutubePage::Video(id)) if is_youtube_id(&id) => Some(id),
            Some(_) => None,
            None => bilibili::download_id(source),
        }
    }

    fn local_download_dir(app: &AppHandle) -> Result<PathBuf, String> {
        Ok(crate::store::storage_paths::app_data_dir(app)?.join("downloads").join("youtube"))
    }

    pub(super) struct Downloads {
        db: rusqlite::Connection,
        local: PathBuf,
    }

    #[derive(Clone, Copy)]
    enum Lookup {
        Listed,
        Readable,
        Verified,
    }

    fn matches_file(metadata: &fs::Metadata, stamp: Option<&str>) -> bool {
        metadata.is_file() && metadata.len() > 0
            && stamp.is_none_or(|saved| youtube_downloads::file_stamp(metadata).as_deref() == Some(saved))
    }

    pub(super) fn inspect(path: &Path, id: &str, stamp: Option<&str>) -> Option<u64> {
        if !path.is_absolute() || !is_media_name(path, id) {
            return None;
        }
        destination::check_directory(path.parent()?).ok()?;
        let metadata = fs::symlink_metadata(path).ok()?;
        matches_file(&metadata, stamp).then_some(metadata.len())
    }

    impl Downloads {
        pub(super) fn open(app: &AppHandle) -> Result<Self, String> {
            Ok(Self { db: media_db::open_db(app)?, local: local_download_dir(app)? })
        }

        fn require_playlist(&self, playlist_id: &str) -> Result<(), String> {
            let exists: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
                [playlist_id], |row| row.get(0),
            ).map_err(|error| error.to_string())?;
            if !exists {
                return Err(DOWNLOAD_CANCELLED.to_string());
            }
            Ok(())
        }

        pub(super) fn lookup(&self, id: &str, playlist_id: Option<&str>) -> Result<Option<PathBuf>, String> {
            Ok(self.lookup_entry(id, playlist_id, None, Lookup::Listed)?.map(|entry| entry.path))
        }

        pub(super) fn readable(&self, id: &str, playlist_id: Option<&str>) -> Result<Option<PathBuf>, String> {
            Ok(self.lookup_entry(id, playlist_id, None, Lookup::Readable)?.map(|entry| entry.path))
        }

        pub(super) fn verified(&self, id: &str, format_key: Option<&str>) -> Result<Option<(PathBuf, String)>, String> {
            Ok(self.lookup_entry(id, None, format_key, Lookup::Verified)?
                .and_then(|entry| Some((entry.path, entry.stamp?))))
        }

        fn lookup_entry(
            &self, id: &str, playlist_id: Option<&str>, format_key: Option<&str>, mode: Lookup,
        ) -> Result<Option<IndexedDownload>, String> {
            for entry in youtube_downloads::candidates(&self.db, id, playlist_id, format_key)? {
                if self.accepts(&entry, mode)? {
                    return Ok(Some(entry));
                }
            }
            // Only YouTube has shared files from before configurable folders.
            if matches!(mode, Lookup::Verified) || !is_youtube_id(id) {
                return Ok(None);
            }
            let Some(path) = find_media_file(&self.local.join(storage_key(id)), id)? else {
                return Ok(None);
            };
            let legacy = IndexedDownload { video_id: id.to_owned(), path, stamp: None };
            Ok(self.accepts(&legacy, mode)?.then_some(legacy))
        }

        fn accepts(&self, entry: &IndexedDownload, mode: Lookup) -> Result<bool, String> {
            let legacy_stamp;
            let stamp = match entry.stamp.as_deref() {
                Some(stamp) => Some(stamp),
                None if matches!(mode, Lookup::Verified) => return Ok(false),
                None => {
                    // Old rows and the legacy directory scan must still respect
                    // an identity recorded for this path in another playlist.
                    let resolved = entry.path.canonicalize().ok();
                    legacy_stamp = youtube_downloads::candidates(&self.db, &entry.video_id, None, None)?
                        .into_iter().find_map(|other| {
                            let saved = other.stamp?;
                            let same = other.path == entry.path || resolved.as_ref().is_some_and(|path| {
                                other.path.canonicalize().is_ok_and(|other| &other == path)
                            });
                            same.then_some(saved)
                        });
                    legacy_stamp.as_deref()
                }
            };
            if inspect(&entry.path, &entry.video_id, stamp).is_none() {
                return Ok(false);
            }
            Ok(matches!(mode, Lookup::Listed) || File::open(&entry.path).and_then(|file| file.metadata())
                .is_ok_and(|metadata| matches_file(&metadata, stamp)))
        }

        fn register(&self, path: &Path, id: &str, job: &DownloadJob, stamp: &str) -> Result<(), String> {
            inspect(path, id, Some(stamp)).ok_or("The downloaded file has changed.")?;
            youtube_downloads::write_entry(&self.db, id, &job.playlist_id, path, Some(&job.format_key()), Some(stamp))
        }

        fn save_staged(&self, source: &Path, id: &str, job: &DownloadJob) -> Result<PathBuf, String> {
            let stamp = fs::symlink_metadata(source).ok().filter(|meta| matches_file(meta, None))
                .and_then(|meta| youtube_downloads::file_stamp(&meta))
                .ok_or("Could not verify the downloaded file.")?;
            let path = destination::publish_staged(source, &job.directory)
                .map_err(|error| format!("Could not save the video in {}: {error}", job.directory.display()))?;
            if let Err(error) = self.register(&path, id, job, &stamp) {
                // Only roll back the file we published, even if its name was reused.
                if inspect(&path, id, Some(&stamp)).is_some() {
                    if let Err(cleanup) = fs::remove_file(&path) {
                        log::warn!("Could not remove an unregistered video download: {cleanup}");
                    }
                }
                return Err(format!("Could not record the downloaded video: {error}"));
            }
            Ok(path)
        }
    }

    fn storage_key(id: &str) -> String {
        // YouTube IDs are case-sensitive even on case-insensitive filesystems.
        id.bytes().map(|byte| format!("{byte:02x}")).collect()
    }

    fn is_media_name(path: &Path, id: &str) -> bool {
        // Also used when deleting files. Never trust a suffix supplied by the index alone.
        if !is_youtube_id(id) && !bilibili::is_download_id(id) {
            return false;
        }
        let extension = path.extension().and_then(|value| value.to_str());
        let stem = path.file_stem().and_then(|value| value.to_str());
        matches!(extension, Some("mp4" | "webm" | "3gp" | "mkv" | "mov" | "flv" | "m4v"))
            && stem.is_some_and(|name| name.ends_with(&format!(" [{id}]")))
    }

    fn find_media_file(directory: &Path, id: &str) -> Result<Option<PathBuf>, String> {
        scan_media_files(directory, id).map_err(|error| error.to_string())
    }

    fn scan_media_files(directory: &Path, id: &str) -> std::io::Result<Option<PathBuf>> {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !is_media_name(&path, id) {
                continue;
            }
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() && metadata.len() > 0 => return Ok(Some(path)),
                Ok(_) => {},
                Err(error) if error.kind() == ErrorKind::NotFound => {},
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    struct StagingDirectory {
        path: PathBuf,
        lease: Option<File>,
    }

    impl StagingDirectory {
        fn create(root: &Path) -> io::Result<Self> {
            let partial = root.join(".partial");
            fs::create_dir_all(&partial)?;
            // A collector must wait until the new directory is leased before inspecting it.
            let _registry = lock_registry(&partial)?;
            let path = partial.join(format!("{STAGING_PREFIX}{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path)?;
            let mut staging = Self { path, lease: None };
            let lease = OpenOptions::new().read(true).write(true).create_new(true)
                .open(staging.path.join(LEASE_FILE))?;
            lease.lock()?;
            staging.lease = Some(lease);
            Ok(staging)
        }

        // Only the lease lives in app storage. The media and FFmpeg output use
        // the chosen drive, even when it is on a different filesystem.
        fn workspace(&self, directory: &Path) -> Result<PathBuf, String> {
            let workspace = workspace_path(&self.path, directory)?;
            fs::create_dir(&workspace).map_err(|error| {
                format!("Cannot write to the download folder {}: {error}", directory.display())
            })?;
            if let Err(error) = json_io::write_json(&self.path.join(WORKSPACE_PARENT), &directory) {
                let _ = fs::remove_dir(&workspace);
                return Err(error);
            }
            Ok(workspace)
        }
    }

    fn workspace_path(lease: &Path, directory: &Path) -> Result<PathBuf, String> {
        let id = lease.file_name().and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(STAGING_PREFIX))
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .ok_or("Invalid download lease.")?;
        if !directory.is_absolute() {
            return Err("Invalid download directory.".to_string());
        }
        Ok(directory.join(format!(".soia-download-{id}")))
    }

    fn remove_staging(lease: &Path) -> Result<(), String> {
        // Never scan or remove arbitrary partial folders in a user directory.
        let parent: Option<PathBuf> = json_io::read_json_or_default(&lease.join(WORKSPACE_PARENT))?;
        if let Some(directory) = parent {
            let workspace = workspace_path(lease, &directory)?;
            if let Err(error) = fs::remove_dir_all(workspace) {
                if error.kind() != ErrorKind::NotFound || !directory.is_dir() {
                    return Err(error.to_string());
                }
            }
        }
        match fs::remove_dir_all(lease) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        }
    }

    impl Drop for StagingDirectory {
        fn drop(&mut self) {
            // On Windows the lease must be closed before removing its directory.
            drop(self.lease.take());
            if let Err(error) = remove_staging(&self.path) {
                log::warn!("Could not remove the video download workspace: {error}");
            }
        }
    }

    fn lock_registry(partial: &Path) -> io::Result<File> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(partial.join(".registry"))?;
        file.lock()?;
        Ok(file)
    }

    fn abandoned_staging(partial: &Path) -> io::Result<Vec<PathBuf>> {
        if !partial.try_exists()? {
            return Ok(Vec::new());
        }
        let _registry = lock_registry(partial)?;
        let mut abandoned = Vec::new();
        for entry in fs::read_dir(partial)? {
            let entry = entry?;
            let name = entry.file_name();
            if !name.to_str().and_then(|name| name.strip_prefix(STAGING_PREFIX))
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            {
                continue;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => (),
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    log::warn!("Could not inspect a download staging directory: {error}");
                    continue;
                }
            }
            match OpenOptions::new().read(true).write(true).open(entry.path().join(LEASE_FILE)) {
                Ok(lease) => match lease.try_lock() {
                    Ok(()) => abandoned.push(entry.path()),
                    Err(TryLockError::WouldBlock) => (),
                    Err(TryLockError::Error(error)) => log::warn!("Could not check a download staging lease: {error}"),
                },
                Err(error) if error.kind() == ErrorKind::NotFound => abandoned.push(entry.path()),
                Err(error) => log::warn!("Could not read a download staging lease: {error}"),
            }
        }
        Ok(abandoned)
    }

    pub(super) fn reclaim_staging(app: &AppHandle) -> Result<(), String> {
        for path in abandoned_staging(&local_download_dir(app)?.join(".partial"))
            .map_err(|error| error.to_string())?
        {
            if let Err(error) = remove_staging(&path) {
                log::warn!("Could not remove an interrupted video download: {error}");
            }
        }
        Ok(())
    }

    enum DownloadPlan {
        Ready(PathBuf),
        Fetch { staging: StagingDirectory, workspace: PathBuf },
    }

    fn prepare_download(index: &Downloads, id: &str, job: &DownloadJob) -> Result<DownloadPlan, String> {
        if let Some(path) = index.readable(id, Some(&job.playlist_id))? {
            return Ok(DownloadPlan::Ready(path));
        }
        let directory = &job.directory;
        destination::prepare_directory(directory, job.custom_directory)
            .map_err(|error| format!("Could not open the download folder {}: {error}", directory.display()))?;
        // Only reuse another playlist's copy if it was requested with the same format.
        let format_key = job.format_key();
        let existing = index.verified(id, Some(&format_key))?;
        if let Some((source, stamp)) = existing.as_ref().filter(|(path, _)| path.parent() == Some(directory)) {
            index.register(source, id, job, stamp)?;
            return Ok(DownloadPlan::Ready(source.clone()));
        }
        let staging = StagingDirectory::create(&index.local).map_err(|error| error.to_string())?;
        let workspace = staging.workspace(directory)?;
        if let Some((source, stamp)) = existing {
            // Copy into the leased workspace first. An interrupted cross-drive
            // copy must never leave a partial video at its final path.
            let copied = workspace.join(source.file_name().ok_or("Missing video filename.")?);
            let mut input = File::open(&source).map_err(|error| error.to_string())?;
            let source_size = |file: &File| {
                let size = inspect(&source, id, Some(&stamp))?;
                matches_file(&file.metadata().ok()?, Some(&stamp)).then_some(size)
            };
            let size = source_size(&input).ok_or("The downloaded file has changed.")?;
            let mut output = File::create_new(&copied).map_err(|error| error.to_string())?;
            let written = io::copy(&mut input, &mut output).and_then(|n| output.sync_all().map(|_| n))
                .map_err(|error| format!("Could not copy the downloaded video: {error}"))?;
            if written != size || source_size(&input) != Some(size) {
                return Err("The downloaded file has changed.".to_string());
            }
            drop(output);
            return index.save_staged(&copied, id, job).map(DownloadPlan::Ready);
        }
        Ok(DownloadPlan::Fetch { staging, workspace })
    }

    const BILIBILI_MULTI_VIDEO: &str = "Interactive and multi-video Bilibili downloads are not supported.";
    const BILIBILI_PREVIEW: &str = "Bilibili only provided a preview. Sign in with an account that has access to the full video and configure Browser Cookies in Settings.";

    fn check_bilibili_output(output: &std::process::Output) -> Result<(), String> {
        // --break-match-filters is the only early stop enabled for this command.
        if output.status.code() == Some(101) {
            return Err(BILIBILI_MULTI_VIDEO.to_owned());
        }
        // Both supporter videos and redirects to premium episodes can return
        // a playable preview with a successful exit and only a warning.
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.lines().any(|line| {
            let line = line.to_ascii_lowercase();
            line.contains("only the preview will be extracted") || line.contains("only preview format is available")
        }) {
            return Err(BILIBILI_PREVIEW.to_owned());
        }
        Ok(())
    }

    pub(super) async fn download(
        app: &AppHandle,
        source: &str,
        job: Arc<DownloadJob>,
        on_progress: Channel<YoutubeDownloadProgress>,
    ) -> Result<PathBuf, String> {
        let id = video_id(source).ok_or("Expected a YouTube or Bilibili video URL.")?;
        let is_bilibili = bilibili::is_download_id(&id);
        let (site, url) = if is_bilibili {
            ("Bilibili", bilibili::video_key(source).ok_or("Expected a Bilibili video URL.")?)
        } else {
            ("YouTube", format!("https://www.youtube.com/watch?v={id}"))
        };
        let _lock = DOWNLOAD_LOCK.lock().await;
        let active = ActiveDownload::start(&job.playlist_id)?;
        let plan = {
            let app = app.clone();
            let id = id.clone();
            let job = job.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let _files = super::DOWNLOAD_FILES_LOCK.lock().map_err(|error| error.to_string())?;
                let index = Downloads::open(&app)?;
                index.require_playlist(&job.playlist_id)?;
                prepare_download(&index, &id, &job)
            }).await.map_err(|error| error.to_string())??
        };
        let (staging, workspace) = match plan {
            DownloadPlan::Ready(path) => return Ok(path),
            DownloadPlan::Fetch { staging, workspace } => (staging, workspace),
        };

        let settings = settings::resolve(app);
        let binary = configured_binary(&settings).map_err(|error| format_failure_message(&error))?;
        let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
        let ffmpeg = ffmpeg_path(&binary);
        let proxy = crate::network::proxy::current_proxy_key(app)?;
        let format = job.format.download_selector(ffmpeg.is_some());
        let output_template = format!("%(title).120B [{id}].%(ext)s");
        run_with_cookie_retry(settings.cookies.browser, |browser| {
            let mut command = ytdlp_command(&binary);
            command.current_dir(&workspace).args([
                "--ignore-config", "--no-playlist", "--windows-filenames",
                "--match-filters", "!is_live", "--socket-timeout", "30", "--retries", "3",
                "--fragment-retries", "3", "--abort-on-unavailable-fragments",
                "--format", &format, "--output", &output_template,
            ]);
            if is_bilibili {
                // A selected part is a single video. Reject interactive branches
                // and multi-video results before yt-dlp enumerates their entries.
                command.args(["--break-match-filters", "!playlist_id", "--playlist-items", "1"]);
            }
            enable_progress(&mut command);
            if let Some(ffmpeg) = &ffmpeg {
                command.arg("--ffmpeg-location").arg(ffmpeg);
            } else {
                command.args(["--fixup", "never"]);
            }
            if let Some(proxy) = &proxy {
                command.arg("--proxy").arg(proxy);
            }
            if let Some(browser) = browser {
                command.arg("--cookies-from-browser").arg(browser);
            }
            command.args(["--", &url]);
            let progress = on_progress.clone();
            let download = download_file(command, active.cancelled.clone(), move |event| {
                let _ = progress.send(event);
            });
            async move {
                let output = download.await?;
                if is_bilibili {
                    check_bilibili_output(&output)?;
                }
                Ok(output)
            }
        }).await.map_err(|error| {
            if *active.cancelled.borrow() || error == DOWNLOAD_CANCELLED {
                return DOWNLOAD_CANCELLED.to_string();
            }
            log::warn!("{site} video download failed: {}", redact_error_for_log(&error));
            download_error(&error, is_bilibili, ffmpeg.is_some())
        })?;

        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _staging = staging;
            let _files = super::DOWNLOAD_FILES_LOCK.lock().map_err(|error| error.to_string())?;
            let index = Downloads::open(&app)?;
            index.require_playlist(&job.playlist_id)?;
            let completed = find_media_file(&workspace, &id)?
                .ok_or_else(|| format!("{site} did not provide a downloadable recording."))?;
            if let Some(path) = index.readable(&id, Some(&job.playlist_id))? {
                return Ok(path);
            }
            index.save_staged(&completed, &id, &job)
        }).await.map_err(|error| error.to_string())?
    }

    fn ffmpeg_path(ytdlp: &Path) -> Option<PathBuf> {
        let binary = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let adjacent = ytdlp.parent().map(|directory| directory.join(binary));
        let path = executable::dependency_path();
        adjacent.into_iter()
            .chain(std::env::split_paths(&path).map(|directory| directory.join(binary)))
            .filter_map(|path| std::path::absolute(path).ok())
            .find(|path| {
                let Ok(metadata) = path.metadata() else { return false; };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                metadata.is_file()
            })
    }

    fn download_error(detail: &str, is_bilibili: bool, can_merge: bool) -> String {
        let text = detail.to_ascii_lowercase();
        if text.contains("no space left on device") || text.contains("not enough space on the disk") {
            return "There is not enough disk space to download this video.".to_string();
        }
        // An anonymous retry can return a preview, a format error or a timeout.
        // Keep the actionable permissions error from the first attempt.
        let (reason, message) = super::super::error::failure_diagnosis(detail);
        if reason == "cookie_permission_denied" {
            return message.to_owned();
        }
        if is_bilibili {
            if let Some(reason @ (BILIBILI_MULTI_VIDEO | BILIBILI_PREVIEW)) = detail.lines().last() {
                return reason.to_owned();
            }
        }
        if reason == "format_unavailable" {
            if !is_bilibili {
                return "YouTube did not provide a downloadable format with both video and audio.".to_string();
            }
            if !can_merge {
                return "No combined video and audio format was found. Install FFmpeg alongside yt-dlp or on PATH to merge separate tracks.".to_string();
            }
        }
        if text.contains("yt-dlp download timed out") {
            return "The download took too long. Check your connection and try again.".to_string();
        }
        message.to_owned()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[cfg(unix)]
        use std::process::Command;

        const VIDEO_ID: &str = "X0-3a2B_yZ1";

        #[test]
        fn youtube_downloads_only_suggest_a_combined_format_for_a_real_format_error() {
            let format_error = "ERROR: [youtube] Requested format is not available";
            let challenge = format!("WARNING: [youtube] n challenge solving failed\n{format_error}");
            assert!(download_error(&challenge, false, false).contains("Deno"));
            assert!(download_error(format_error, false, false).contains("both video and audio"));
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn anonymous_download_errors_preserve_cookie_permission_guidance() {
            let cookies = "ERROR: Could not read browser cookies: Permission denied";
            for retry in [BILIBILI_PREVIEW, "ERROR: Requested format is not available", "yt-dlp download timed out"] {
                let detail = format!("{cookies}\n{retry}");
                assert_eq!(download_error(&detail, retry == BILIBILI_PREVIEW, false), format_failure_message(cookies));
            }
            assert_eq!(download_error(BILIBILI_PREVIEW, true, false), BILIBILI_PREVIEW);
        }

        #[test]
        fn youtube_url_variants_share_one_download_identity() {
            for url in [
                "https://www.youtube.com/watch?v=X0-3a2B_yZ1&list=other",
                "https://youtu.be/X0-3a2B_yZ1?t=24",
                "https://m.youtube.com/shorts/X0-3a2B_yZ1/",
                "https://music.youtube.com/watch?v=X0-3a2B_yZ1",
                "https://www.youtube-nocookie.com/embed/X0-3a2B_yZ1",
            ] {
                assert_eq!(video_id(url).as_deref(), Some(VIDEO_ID));
            }
            for url in [
                "https://www.youtube.com/playlist?list=X0-3a2B_yZ1",
                "https://example.com/watch?v=X0-3a2B_yZ1",
                "https://www.youtube.com@other.test/watch?v=X0-3a2B_yZ1",
                "https://youtu.be/X0-3a2B_yZ1/extra",
                "https://www.youtube.com/watch?v=..%2fsecret",
            ] {
                assert_eq!(video_id(url), None);
            }
            assert!(!storage_key(VIDEO_ID).eq_ignore_ascii_case(&storage_key(&VIDEO_ID.to_ascii_lowercase())));
        }

        #[test]
        fn local_lookup_rejects_partial_empty_and_unrelated_files() {
            let directory = temporary_root();
            assert_eq!(find_media_file(&directory.path, VIDEO_ID).unwrap(), None);
            fs::create_dir(&directory.path).unwrap();
            fs::write(directory.path.join("Video [X0-3a2B_yZ1].mp4.part"), [1]).unwrap();
            fs::write(directory.path.join("Video [X0-3a2B_yZ1].mp4"), []).unwrap();
            fs::write(directory.path.join("Unrelated.mp4"), [1]).unwrap();
            assert_eq!(find_media_file(&directory.path, VIDEO_ID).unwrap(), None);

            let completed = directory.path.join("Video [X0-3a2B_yZ1].webm");
            fs::write(&completed, [1]).unwrap();
            assert_eq!(find_media_file(&directory.path, VIDEO_ID).unwrap(), Some(completed));
        }

        fn temporary_root() -> StagingDirectory {
            StagingDirectory {
                path: std::env::temp_dir().join(format!("soia-download-test-{}", uuid::Uuid::new_v4())),
                lease: None,
            }
        }

        fn test_downloads(root: &Path) -> Downloads {
            fs::create_dir_all(root).unwrap();
            let mut db = rusqlite::Connection::open(root.join("media.db")).unwrap();
            media_db::ensure_schema(&mut db).unwrap();
            Downloads { db, local: root.join("private") }
        }

        fn test_job(playlist_id: &str, name: &str, root: &Path) -> DownloadJob {
            DownloadJob::resolve(
                playlist_id.to_string(), Default::default(),
                || Ok(root.join(destination::playlist_folder_name(name))), Default::default(),
            ).unwrap()
        }

        #[tokio::test]
        async fn cancellation_targets_only_the_current_playlist_and_includes_retries() {
            let _lock = DOWNLOAD_LOCK.lock().await;
            let active = ActiveDownload::start("one").unwrap();
            let running = active.cancelled.clone();
            super::super::cancel_playlist("two");
            assert!(!*running.borrow());
            super::super::cancel_playlist("one");
            assert!(*running.borrow());
            let retry = active.cancelled.clone();
            assert!(*retry.borrow());
            drop(active);
            let next = ActiveDownload::start("two").unwrap();
            assert!(!*next.cancelled.borrow());
        }

        #[test]
        fn deleted_playlists_cannot_prepare_or_publish_downloads() {
            let root = temporary_root();
            let index = test_downloads(&root.path);
            index.db.execute(
                "INSERT INTO playlists (id, name, created_at, updated_at, order_index)
                 VALUES ('one', 'Music', 1, 1, 1)",
                [],
            ).unwrap();
            index.require_playlist("one").unwrap();
            index.db.execute("DELETE FROM playlists WHERE id = 'one'", []).unwrap();
            assert_eq!(index.require_playlist("one").unwrap_err(), DOWNLOAD_CANCELLED);
        }

        #[test]
        fn playlist_overrides_are_frozen_and_only_matching_formats_can_be_copied() {
            use crate::ytdlp::{YtdlpFormatSettings, YtdlpVideoCodec};
            let root = temporary_root();
            let index = test_downloads(&root.path);
            index.db.execute(
                "INSERT INTO playlists (id, name, created_at, updated_at, order_index)
                 VALUES ('one', 'Music', 1, 1, 1)",
                [],
            ).unwrap();
            let selected = root.path.join("Selected");
            fs::create_dir(&selected).unwrap();
            let overrides = youtube_downloads::PlaylistDownloadSettings {
                directory: Some(selected.to_string_lossy().into_owned()),
                max_height: Some(720),
                video_codec: Some("VP9".into()),
            };
            youtube_downloads::save_settings(&index.db, "one", &overrides).unwrap();
            let capture = || DownloadJob::resolve(
                "one".to_string(), youtube_downloads::load_settings(&index.db, "one").unwrap(),
                || Ok(root.path.join("Music")), YtdlpFormatSettings::default(),
            ).unwrap();
            let job = capture();
            youtube_downloads::save_settings(&index.db, "one", &Default::default()).unwrap();
            assert_eq!(capture().directory, root.path.join("Music"));
            assert_eq!(capture().format_key(), "1080:Auto");
            assert_eq!(job.directory, selected);
            let selector = job.format.download_selector(true);
            assert!(selector.contains("height<=720") && selector.contains("vp9|vp09"));
            let DownloadPlan::Fetch { staging, workspace } = prepare_download(&index, VIDEO_ID, &job).unwrap()
                else { panic!() };
            let source = workspace.join("Song [X0-3a2B_yZ1].webm");
            fs::write(&source, b"video").unwrap();
            let path = index.save_staged(&source, VIDEO_ID, &job).unwrap();
            drop(staging);
            assert_eq!(path.parent(), Some(selected.as_path()));

            let mut other = test_job("two", "Other", &root.path);
            other.format.max_height = 720;
            assert!(matches!(prepare_download(&index, VIDEO_ID, &other).unwrap(), DownloadPlan::Fetch { .. }));
            other.format = YtdlpFormatSettings { max_height: 1080, video_codec: YtdlpVideoCodec::Vp9 };
            assert!(matches!(prepare_download(&index, VIDEO_ID, &other).unwrap(), DownloadPlan::Fetch { .. }));
            other.format.max_height = 720;
            assert!(matches!(prepare_download(&index, VIDEO_ID, &other).unwrap(), DownloadPlan::Ready(_)));
        }

        #[test]
        fn playlist_files_survive_restarts_and_folder_changes_and_can_be_reused() {
            let root = temporary_root();
            let index = test_downloads(&root.path);
            let downloads = root.path.join("Downloads");
            let filename = "Song [X0-3a2B_yZ1].mp4";
            let job = test_job("one", "音乐", &downloads);
            let directory = job.directory.clone();
            let plan = prepare_download(&index, VIDEO_ID, &job).unwrap();
            let DownloadPlan::Fetch { staging, workspace } = plan else { panic!() };
            assert_eq!(directory, downloads.join("音乐"));
            assert_eq!(workspace.parent(), Some(directory.as_path()));
            let source = workspace.join(filename);
            fs::write(&source, b"video").unwrap();
            assert!(index.lookup(VIDEO_ID, None).unwrap().is_none());
            let first = index.save_staged(&source, VIDEO_ID, &job).unwrap();
            drop(staging);
            assert!(!workspace.exists());
            assert_eq!(first, directory.join(filename));
            drop(index);

            let index = test_downloads(&root.path);
            assert_eq!(index.lookup(VIDEO_ID, None).unwrap().as_ref(), Some(&first));
            assert!(index.lookup(VIDEO_ID, Some("two")).unwrap().is_none());
            let other = root.path.join("Other folder");
            let DownloadPlan::Ready(existing) =
                prepare_download(&index, VIDEO_ID, &test_job("one", "Renamed", &other)).unwrap() else { panic!() };
            assert_eq!(existing, first);
            assert!(!other.exists());
            let DownloadPlan::Ready(second) =
                prepare_download(&index, VIDEO_ID, &test_job("two", "Other", &other)).unwrap() else { panic!() };
            assert_eq!(second, other.join("Other").join(filename));
            fs::remove_file(first).unwrap();
            assert_eq!(fs::read(&second).unwrap(), b"video");
            assert_eq!(index.lookup(VIDEO_ID, None).unwrap(), Some(second));
            assert!(index.lookup(VIDEO_ID, Some("one")).unwrap().is_none());
        }

        #[test]
        fn legacy_downloads_remain_available_without_moving_files() {
            let root = temporary_root();
            let index = test_downloads(&root.path);
            let directory = index.local.join(storage_key(VIDEO_ID));
            fs::create_dir_all(&directory).unwrap();
            let old = directory.join("Song [X0-3a2B_yZ1].mp4");
            fs::write(&old, b"video").unwrap();
            assert_eq!(index.lookup(VIDEO_ID, Some("any")).unwrap().as_ref(), Some(&old));
            assert_eq!(index.lookup(VIDEO_ID, None).unwrap(), Some(old));
        }

        #[test]
        fn registry_failure_does_not_leave_a_duplicate_or_delete_an_existing_file() {
            let root = temporary_root();
            let index = test_downloads(&root.path);
            let job = test_job("one", "Music", &root.path);
            let directory = &job.directory;
            let plan = prepare_download(&index, VIDEO_ID, &job).unwrap();
            let DownloadPlan::Fetch { staging: _lease, workspace } = plan else { panic!() };
            let filename = "Song [X0-3a2B_yZ1].mp4";
            let source = workspace.join(filename);
            let original = directory.join(filename);
            fs::write(&source, b"new download").unwrap();
            fs::write(&original, b"original file").unwrap();
            index.db.execute_batch("PRAGMA query_only = ON").unwrap();
            assert!(index.save_staged(&source, VIDEO_ID, &job).is_err());
            assert_eq!(fs::read(original).unwrap(), b"original file");
            assert!(!directory.join(format!("(2) {filename}")).exists());
        }

        #[test]
        fn interrupted_cleanup_can_retry_when_the_download_drive_returns() {
            let root = temporary_root();
            let staging = StagingDirectory::create(&root.path).unwrap();
            let folder = root.path.join("Downloads");
            fs::create_dir(&folder).unwrap();
            let workspace = staging.workspace(&folder).unwrap();
            let lease = staging.path.clone();
            let offline = root.path.join("offline");
            fs::rename(&folder, &offline).unwrap();
            drop(staging);
            assert!(lease.exists());
            fs::rename(offline, &folder).unwrap();
            remove_staging(&lease).unwrap();
            assert!(!workspace.exists());
            assert!(!lease.exists());
        }

        #[test]
        fn startup_distinguishes_interrupted_downloads_from_live_and_unmanaged_directories() {
            let root = temporary_root();
            let live = StagingDirectory::create(&root.path).unwrap();
            let mut interrupted = StagingDirectory::create(&root.path).unwrap();
            let folder = root.path.join("Downloads");
            fs::create_dir(&folder).unwrap();
            let workspace = interrupted.workspace(&folder).unwrap();
            fs::write(workspace.join("video.mp4.part"), [1]).unwrap();
            let untouched = folder.join(".soia-download-other");
            fs::create_dir(&untouched).unwrap();
            let partial = root.path.join(".partial");
            let legacy = partial.join(uuid::Uuid::new_v4().to_string());
            fs::create_dir(&legacy).unwrap();
            fs::write(interrupted.path.join("download.mp4.part"), [1]).unwrap();
            let cancelled = StagingDirectory::create(&root.path).unwrap();
            let cancelled_path = cancelled.path.clone();
            drop(cancelled);
            assert!(!cancelled_path.exists());

            // Simulate the OS releasing the lease without running the cleanup destructor.
            interrupted.lease.take().unwrap().unlock().unwrap();
            let abandoned = abandoned_staging(&partial).unwrap();
            assert_eq!(abandoned, [interrupted.path.clone()]);
            for path in abandoned {
                remove_staging(&path).unwrap();
            }
            assert!(!workspace.exists());
            assert!(untouched.exists());
            assert!(live.path.exists());
            assert!(legacy.exists());
            assert!(!interrupted.path.exists());
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn forwards_progress_while_the_process_is_running_and_preserves_diagnostics() {
            let root = temporary_root();
            let staging = StagingDirectory::create(&root.path).unwrap();
            let mut command = Command::new("/bin/sh");
            command.current_dir(&staging.path).args(["-c", concat!(
                "printf '%s\\n' 'Not a progress line' ",
                r#"'__SOIA_YTDLP_PROGRESS__ {"type":"download","status":"downloading","downloadedBytes":512}'"#,
                "; printf '%s\\n' 'Downloader diagnostic' >&2; ",
                "until test -f finished; do sleep 0.05; done; exit 3",
            )]);
            let (_shutdown, signal) = watch::channel(false);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::spawn(download_file(command, signal, move |progress| {
                let _ = tx.send(progress);
            }));

            let progress = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap();
            assert!(matches!(progress, Some(YoutubeDownloadProgress::Downloading { downloaded_bytes: Some(512), .. })));
            assert!(!task.is_finished());
            fs::write(staging.path.join("finished"), []).unwrap();
            let output = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
            assert_eq!(output.status.code(), Some(3));
            assert_eq!(output.stderr, b"Downloader diagnostic\n");
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn shutdown_stops_the_download_process_and_its_children() {
            let root = temporary_root();
            let staging = StagingDirectory::create(&root.path).unwrap();
            let ready = staging.path.join("ready");
            let survived = staging.path.join("survived");
            let mut command = Command::new("/bin/sh");
            command.current_dir(&staging.path)
                .args(["-c", "(sleep 2; touch survived) & touch ready; wait"]);
            let (shutdown, signal) = watch::channel(false);
            let download = tokio::spawn(download_file(command, signal, |_| {}));
            tokio::time::timeout(Duration::from_secs(5), async {
                while !ready.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap();

            shutdown.send_replace(true);
            let result = tokio::time::timeout(Duration::from_secs(2), download).await.unwrap().unwrap();
            assert_eq!(result.unwrap_err(), DOWNLOAD_CANCELLED);
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(!survived.exists(), "the downloader's child survived shutdown");
        }
    }
}
