use std::collections::HashMap;
use std::path::PathBuf;
use tauri::{ipc::Channel, AppHandle};

#[cfg(desktop)]
use desktop::{download, find_media_file, local_download_dir, storage_key, video_id};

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

pub(crate) fn find(app: &AppHandle, url: &str) -> Result<Option<PathBuf>, String> {
    #[cfg(desktop)]
    if let Some(id) = video_id(url) {
        return find_media_file(&local_download_dir(app)?.join(storage_key(&id)), &id);
    }
    #[cfg(not(desktop))]
    let _ = (app, url);
    Ok(None)
}

#[tauri::command]
pub(crate) async fn get_youtube_downloads(
    app: AppHandle,
    urls: Vec<String>,
) -> Result<HashMap<String, PathBuf>, String> {
    let mut downloads = HashMap::new();
    for url in urls {
        if let Some(path) = find(&app, &url)? {
            downloads.insert(url, path);
        }
    }
    Ok(downloads)
}

#[tauri::command]
pub(crate) async fn download_youtube_video(
    app: AppHandle,
    url: String,
    on_progress: Channel<YoutubeDownloadProgress>,
) -> Result<PathBuf, String> {
    #[cfg(desktop)]
    return download(&app, &url, on_progress).await;

    #[cfg(not(desktop))]
    {
        let _ = (app, url, on_progress);
        Err("YouTube downloads are available on desktop.".to_string())
    }
}

#[tauri::command]
pub(crate) async fn reveal_youtube_download(app: AppHandle, url: String) -> Result<(), String> {
    let path = find(&app, &url)?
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

    const STAGING_PREFIX: &str = "download-";
    const LEASE_FILE: &str = ".lease";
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

    pub(super) fn local_download_dir(app: &AppHandle) -> Result<PathBuf, String> {
        app.path().app_local_data_dir()
            .map(|path| path.join("downloads").join("youtube"))
            .map_err(|error| error.to_string())
    }

    pub(super) fn storage_key(id: &str) -> String {
        // YouTube IDs are case-sensitive even on case-insensitive filesystems.
        id.bytes().map(|byte| format!("{byte:02x}")).collect()
    }

    pub(super) fn find_media_file(directory: &Path, id: &str) -> Result<Option<PathBuf>, String> {
        scan_media_files(directory, id).map_err(|error| error.to_string())
    }

    fn scan_media_files(directory: &Path, id: &str) -> std::io::Result<Option<PathBuf>> {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let expected_suffix = format!(" [{id}]");
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let extension = path.extension().and_then(|value| value.to_str());
            let stem = path.file_stem().and_then(|value| value.to_str());
            if !matches!(extension, Some("mp4" | "webm" | "3gp" | "mkv" | "mov" | "flv" | "m4v"))
                || !stem.is_some_and(|name| name.ends_with(&expected_suffix))
            {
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
    }

    impl Drop for StagingDirectory {
        fn drop(&mut self) {
            // On Windows the lease must be closed before removing its directory.
            drop(self.lease.take());
            let _ = fs::remove_dir_all(&self.path);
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
            if let Err(error) = fs::remove_dir_all(path) {
                if error.kind() != ErrorKind::NotFound {
                    log::warn!("Could not remove an interrupted YouTube download: {error}");
                }
            }
        }
        Ok(())
    }

    pub(super) async fn download(
        app: &AppHandle,
        source: &str,
        on_progress: Channel<YoutubeDownloadProgress>,
    ) -> Result<PathBuf, String> {
        let id = video_id(source).ok_or_else(|| "Expected a YouTube video URL.".to_string())?;
        let root = local_download_dir(app)?;
        let destination = root.join(storage_key(&id));
        let _lock = DOWNLOAD_LOCK.lock().await;
        if *SHUTTING_DOWN.borrow() {
            return Err(DOWNLOAD_CANCELLED.to_string());
        }
        if let Some(path) = find_media_file(&destination, &id)? {
            return Ok(path);
        }

        let settings = settings::resolve(app);
        let binary = configured_binary(&settings).map_err(|error| format_failure_message(&error))?;
        let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
        let ffmpeg = ffmpeg_path(&binary);
        let proxy = crate::network::proxy::current_proxy_key(app)?;
        let staging = StagingDirectory::create(&root).map_err(|error| error.to_string())?;
        let format = settings.format.download_selector(ffmpeg.is_some());
        let output_template = format!("%(title).120B [{id}].%(ext)s");
        let url = format!("https://www.youtube.com/watch?v={id}");
        run_with_cookie_retry(settings.cookies.browser, |browser| {
            let mut command = Command::new(&binary);
            hide_windows_console(&mut command);
            command.current_dir(&staging.path).args([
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

        let completed = find_media_file(&staging.path, &id)?
            .ok_or_else(|| "YouTube did not provide a downloadable recording.".to_string())?;
        if let Some(path) = find_media_file(&destination, &id)? {
            return Ok(path);
        }
        let filename = completed.file_name()
            .ok_or_else(|| "The downloaded file has no filename.".to_string())?;
        fs::create_dir_all(&destination).map_err(|error| error.to_string())?;
        let path = destination.join(filename);
        fs::rename(completed, &path).map_err(|error| error.to_string())?;
        Ok(path)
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

        #[test]
        fn startup_distinguishes_interrupted_downloads_from_live_and_unmanaged_directories() {
            let root = temporary_root();
            let live = StagingDirectory::create(&root.path).unwrap();
            let mut interrupted = StagingDirectory::create(&root.path).unwrap();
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
                fs::remove_dir_all(path).unwrap();
            }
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
