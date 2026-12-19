use std::collections::HashMap;
use std::path::PathBuf;
use tauri::{ipc::Channel, AppHandle};
#[cfg(desktop)]
use tauri::Manager;

#[cfg(desktop)]
mod destination;
#[cfg(desktop)]
mod process;
mod progress;

use progress::YoutubeDownloadProgress;

#[cfg(desktop)]
pub(crate) fn reclaim_staging_on_startup(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(error) = desktop::reclaim_staging(&app) {
            log::warn!("Could not clean interrupted YouTube downloads: {error}");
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
            desktop::Downloads::open(&app)?.lookup(&id, playlist_id.as_deref())
        }).await.map_err(|error| error.to_string())?;
    }
    #[cfg(not(desktop))]
    let _ = (app, url, playlist_id);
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

// Keep the selected path in Rust. Each queued job holds one resource until
// all its videos have finished, even if the download setting changes.
#[cfg(desktop)]
struct DownloadRoot(PathBuf);

#[cfg(desktop)]
impl tauri::Resource for DownloadRoot {}

#[tauri::command]
pub(crate) fn capture_youtube_download_root(webview: tauri::Webview) -> Result<tauri::ResourceId, String> {
    #[cfg(desktop)]
    {
        let root = desktop::download_root(webview.app_handle())?;
        Ok(webview.resources_table().add(DownloadRoot(root)))
    }
    #[cfg(not(desktop))]
    {
        let _ = webview;
        Err("YouTube downloads are available on desktop.".to_string())
    }
}

#[tauri::command]
pub(crate) async fn download_youtube_video(
    webview: tauri::Webview,
    url: String,
    playlist_id: String,
    playlist_name: String,
    download_root_id: tauri::ResourceId,
    on_progress: Channel<YoutubeDownloadProgress>,
) -> Result<PathBuf, String> {
    #[cfg(desktop)]
    {
        let root = webview.resources_table().get::<DownloadRoot>(download_root_id)
            .map_err(|_| "The download folder is no longer available. Try again.".to_string())?;
        desktop::download(webview.app_handle(), &url, playlist_id, playlist_name, root.0.clone(), on_progress).await
    }

    #[cfg(not(desktop))]
    {
        let _ = (webview, url, playlist_id, playlist_name, download_root_id, on_progress);
        Err("YouTube downloads are available on desktop.".to_string())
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
    use std::process::Command;
    use std::sync::LazyLock;
    use std::time::Duration;
    use tauri::{ipc::Channel, AppHandle, Manager};
    use tokio::sync::watch;
    use url::Url;

    use super::super::{
        configured_binary, format_failure_message, hide_windows_console, redact_error_for_log,
        run_with_cookie_retry, settings,
    };

    use super::process::{download_file, DOWNLOAD_CANCELLED};
    use super::progress::{enable_progress, YoutubeDownloadProgress};
    use super::destination;
    use crate::store::{json_io, media_db, ui_state_store, youtube_downloads};

    const STAGING_PREFIX: &str = "download-";
    const LEASE_FILE: &str = ".lease";
    const WORKSPACE_PARENT: &str = "workspace.json";
    static DOWNLOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static SHUTTING_DOWN: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

    pub(super) fn shutdown() {
        if SHUTTING_DOWN.send_replace(true) || DOWNLOAD_LOCK.try_lock().is_ok() {
            return;
        }
        // Wait for the downloader to stop and drop its staging directory before Tauri exits.
        tauri::async_runtime::block_on(async {
            if tokio::time::timeout(Duration::from_secs(3), DOWNLOAD_LOCK.lock()).await.is_err() {
                log::warn!("Timed out stopping the YouTube download during application exit");
            }
        });
    }

    pub(super) fn video_id(source: &str) -> Option<String> {
        let url = Url::parse(source.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty() || url.password().is_some() || url.port().is_some()
        {
            return None;
        }

        let path = url.path().trim_end_matches('/');
        let id = match url.host_str()? {
            "youtu.be" | "www.youtu.be" => path.strip_prefix('/')?.to_string(),
            "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
                if path == "/watch" {
                    url.query_pairs().find(|(key, _)| key == "v")?.1.into_owned()
                } else {
                    let (kind, id) = path.strip_prefix('/')?.split_once('/')?;
                    if !matches!(kind, "shorts" | "live" | "embed" | "v") {
                        return None;
                    }
                    id.to_string()
                }
            }
            "youtube-nocookie.com" | "www.youtube-nocookie.com" => {
                path.strip_prefix("/embed/")?.to_string()
            }
            _ => return None,
        };
        (id.len() == 11 && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
            .then_some(id)
    }

    fn local_download_dir(app: &AppHandle) -> Result<PathBuf, String> {
        Ok(crate::store::storage_paths::app_data_dir(app)?.join("downloads").join("youtube"))
    }

    pub(super) fn download_root(app: &AppHandle) -> Result<PathBuf, String> {
        match ui_state_store::load_youtube_download_dir(app)? {
            Some(value) => {
                let path = PathBuf::from(value);
                if !path.is_absolute() {
                    return Err("Choose an absolute download folder in Settings > Tools.".to_string());
                }
                Ok(path)
            }
            None => app.path().download_dir()
                .or_else(|_| app.path().home_dir().map(|home| home.join("Downloads")))
                .map_err(|_| "Could not locate Downloads. Choose a folder in Settings > Tools.".to_string()),
        }
    }

    pub(super) struct Downloads {
        db: rusqlite::Connection,
        local: PathBuf,
    }

    impl Downloads {
        pub(super) fn open(app: &AppHandle) -> Result<Self, String> {
            Ok(Self { db: media_db::open_db(app)?, local: local_download_dir(app)? })
        }

        pub(super) fn lookup(&self, id: &str, playlist_id: Option<&str>) -> Result<Option<PathBuf>, String> {
            for path in youtube_downloads::paths(&self.db, id, playlist_id)? {
                if path.is_absolute() && is_media_name(&path, id)
                    && fs::symlink_metadata(&path).is_ok_and(|file| file.is_file() && file.len() > 0)
                {
                    return Ok(Some(path));
                }
            }
            // Downloads made before configurable folders were shared by video ID.
            find_media_file(&self.local.join(storage_key(id)), id)
        }

        fn save_staged(&self, source: &Path, directory: &Path, id: &str, playlist_id: &str) -> Result<PathBuf, String> {
            let path = destination::publish_staged(source, directory)
                .map_err(|error| format!("Could not save the video in {}: {error}", directory.display()))?;
            if let Err(error) = youtube_downloads::register(&self.db, id, playlist_id, &path) {
                // Only roll back the new file created by publish_staged, never an existing copy.
                if let Err(cleanup) = fs::remove_file(&path) {
                    log::warn!("Could not remove an unregistered YouTube download: {cleanup}");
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
                log::warn!("Could not remove the YouTube download workspace: {error}");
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
                    log::warn!("Could not inspect a YouTube staging directory: {error}");
                    continue;
                }
            }
            match OpenOptions::new().read(true).write(true).open(entry.path().join(LEASE_FILE)) {
                Ok(lease) => match lease.try_lock() {
                    Ok(()) => abandoned.push(entry.path()),
                    Err(TryLockError::WouldBlock) => (),
                    Err(TryLockError::Error(error)) => log::warn!("Could not check a YouTube staging lease: {error}"),
                },
                Err(error) if error.kind() == ErrorKind::NotFound => abandoned.push(entry.path()),
                Err(error) => log::warn!("Could not read a YouTube staging lease: {error}"),
            }
        }
        Ok(abandoned)
    }

    pub(super) fn reclaim_staging(app: &AppHandle) -> Result<(), String> {
        for path in abandoned_staging(&local_download_dir(app)?.join(".partial"))
            .map_err(|error| error.to_string())?
        {
            if let Err(error) = remove_staging(&path) {
                log::warn!("Could not remove an interrupted YouTube download: {error}");
            }
        }
        Ok(())
    }

    enum DownloadPlan {
        Ready(PathBuf),
        Fetch { directory: PathBuf, staging: StagingDirectory, workspace: PathBuf },
    }

    fn prepare_download(
        index: &Downloads,
        id: &str,
        playlist_id: &str,
        playlist_name: &str,
        root: &Path,
    ) -> Result<DownloadPlan, String> {
        if let Some(path) = index.lookup(id, Some(playlist_id))? {
            return Ok(DownloadPlan::Ready(path));
        }
        let directory = destination::playlist_directory(root, playlist_name)
            .map_err(|error| format!("Could not create a playlist folder in {}: {error}", root.display()))?;
        let existing = index.lookup(id, None)?;
        if let Some(source) = existing.as_ref().filter(|path| path.parent() == Some(&directory)) {
            youtube_downloads::register(&index.db, id, playlist_id, source)?;
            return Ok(DownloadPlan::Ready(source.clone()));
        }
        let staging = StagingDirectory::create(&index.local).map_err(|error| error.to_string())?;
        let workspace = staging.workspace(&directory)?;
        if let Some(source) = existing {
            // Copy into the leased workspace first. An interrupted cross-drive
            // copy must never leave a partial video at its final path.
            let copied = workspace.join(source.file_name().ok_or("Missing video filename.")?);
            let mut input = File::open(&source).map_err(|error| error.to_string())?;
            let mut output = File::create_new(&copied).map_err(|error| error.to_string())?;
            io::copy(&mut input, &mut output).and_then(|_| output.sync_all())
                .map_err(|error| format!("Could not copy the downloaded video: {error}"))?;
            drop(output);
            return index.save_staged(&copied, &directory, id, playlist_id).map(DownloadPlan::Ready);
        }
        Ok(DownloadPlan::Fetch { directory, staging, workspace })
    }

    pub(super) async fn download(
        app: &AppHandle,
        source: &str,
        playlist_id: String,
        playlist_name: String,
        root: PathBuf,
        on_progress: Channel<YoutubeDownloadProgress>,
    ) -> Result<PathBuf, String> {
        let id = video_id(source).ok_or_else(|| "Expected a YouTube video URL.".to_string())?;
        let _lock = DOWNLOAD_LOCK.lock().await;
        if *SHUTTING_DOWN.borrow() {
            return Err(DOWNLOAD_CANCELLED.to_string());
        }
        let plan = {
            let app = app.clone();
            let id = id.clone();
            let playlist_id = playlist_id.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let index = Downloads::open(&app)?;
                prepare_download(&index, &id, &playlist_id, &playlist_name, &root)
            }).await.map_err(|error| error.to_string())??
        };
        let (directory, staging, workspace) = match plan {
            DownloadPlan::Ready(path) => return Ok(path),
            DownloadPlan::Fetch { directory, staging, workspace } => (directory, staging, workspace),
        };

        let settings = settings::resolve(app);
        let binary = configured_binary(&settings).map_err(|error| format_failure_message(&error))?;
        let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
        let ffmpeg = ffmpeg_path(&binary);
        let proxy = crate::network::proxy::current_proxy_key(app)?;
        let format = settings.format.download_selector(ffmpeg.is_some());
        let output_template = format!("%(title).120B [{id}].%(ext)s");
        let url = format!("https://www.youtube.com/watch?v={id}");
        run_with_cookie_retry(settings.cookies.browser, |browser| {
            let mut command = Command::new(&binary);
            hide_windows_console(&mut command);
            command.current_dir(&workspace).args([
                "--ignore-config", "--no-playlist", "--windows-filenames",
                "--match-filters", "!is_live", "--socket-timeout", "30", "--retries", "3",
                "--fragment-retries", "3", "--abort-on-unavailable-fragments",
                "--format", &format, "--output", &output_template,
            ]);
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
            download_file(command, SHUTTING_DOWN.subscribe(), move |event| {
                let _ = progress.send(event);
            })
        }).await.map_err(|error| {
            if error == DOWNLOAD_CANCELLED {
                return error;
            }
            log::warn!("YouTube video download failed: {}", redact_error_for_log(&error));
            download_error(&error)
        })?;

        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _staging = staging;
            let completed = find_media_file(&workspace, &id)?
                .ok_or_else(|| "YouTube did not provide a downloadable recording.".to_string())?;
            let index = Downloads::open(&app)?;
            if let Some(path) = index.lookup(&id, Some(&playlist_id))? {
                return Ok(path);
            }
            index.save_staged(&completed, &directory, &id, &playlist_id)
        }).await.map_err(|error| error.to_string())?
    }

    fn ffmpeg_path(ytdlp: &Path) -> Option<PathBuf> {
        let binary = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let adjacent = ytdlp.parent().map(|directory| directory.join(binary));
        let path = std::env::var_os("PATH").unwrap_or_default();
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

    fn download_error(detail: &str) -> String {
        let text = detail.to_ascii_lowercase();
        if text.contains("no space left on device") || text.contains("not enough space on the disk") {
            return "There is not enough disk space to download this video.".to_string();
        }
        if text.contains("requested format is not available") || text.contains("no video formats found") {
            return "YouTube did not provide a downloadable format with both video and audio.".to_string();
        }
        if text.contains("yt-dlp download timed out") {
            return "The download took too long. Check your connection and try again.".to_string();
        }
        format_failure_message(detail)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const VIDEO_ID: &str = "X0-3a2B_yZ1";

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

        #[test]
        fn playlist_files_survive_restarts_and_folder_changes_and_can_be_reused() {
            let root = temporary_root();
            let index = test_downloads(&root.path);
            let downloads = root.path.join("Downloads");
            let filename = "Song [X0-3a2B_yZ1].mp4";
            let plan = prepare_download(&index, VIDEO_ID, "one", "音乐", &downloads).unwrap();
            let DownloadPlan::Fetch { directory, staging, workspace } = plan else { panic!() };
            assert_eq!(directory, downloads.join("音乐"));
            assert_eq!(workspace.parent(), Some(directory.as_path()));
            let source = workspace.join(filename);
            fs::write(&source, b"video").unwrap();
            assert!(index.lookup(VIDEO_ID, None).unwrap().is_none());
            let first = index.save_staged(&source, &directory, VIDEO_ID, "one").unwrap();
            drop(staging);
            assert!(!workspace.exists());
            assert_eq!(first, directory.join(filename));
            drop(index);

            let index = test_downloads(&root.path);
            assert_eq!(index.lookup(VIDEO_ID, None).unwrap().as_ref(), Some(&first));
            assert!(index.lookup(VIDEO_ID, Some("two")).unwrap().is_none());
            let other = root.path.join("Other folder");
            let DownloadPlan::Ready(existing) =
                prepare_download(&index, VIDEO_ID, "one", "Renamed", &other).unwrap() else { panic!() };
            assert_eq!(existing, first);
            assert!(!other.exists());
            let DownloadPlan::Ready(second) =
                prepare_download(&index, VIDEO_ID, "two", "Other", &other).unwrap() else { panic!() };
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
            let plan = prepare_download(&index, VIDEO_ID, "one", "Music", &root.path).unwrap();
            let DownloadPlan::Fetch { directory, staging: _lease, workspace } = plan else { panic!() };
            let filename = "Song [X0-3a2B_yZ1].mp4";
            let source = workspace.join(filename);
            let original = directory.join(filename);
            fs::write(&source, b"new download").unwrap();
            fs::write(&original, b"original file").unwrap();
            index.db.execute_batch("PRAGMA query_only = ON").unwrap();
            assert!(index.save_staged(&source, &directory, VIDEO_ID, "one").is_err());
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
