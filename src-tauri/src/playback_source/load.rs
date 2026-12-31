use super::resolve::ResolvedPlaybackSourceResult;
use crate::core::playback_loading::LoadCommandMode;
use crate::media_gateway::HttpSourceOptions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(crate) struct PreparedPlaybackSource {
    pub playback_url: String,
    pub mpv_load_options: Vec<String>,
    pub command_mode: LoadCommandMode,
    pub title: Option<String>,
    pub is_live_playback: bool,
    pub resolution_error: Option<String>,
    pub is_local_download: bool,
    pub resolver_retry: Option<crate::ytdlp::resolver::Retry>,
    pub(crate) preview: Option<crate::ytdlp::storyboard::PreviewSource>,
}

fn local_file_path(source: &str) -> Option<PathBuf> {
    let source = source.trim();
    if source.is_empty() || source == "-" || source.starts_with('~') {
        return None;
    }
    if Path::new(source).is_absolute() {
        return Some(PathBuf::from(source));
    }
    if source.starts_with("\\\\") {
        // Non-native UNC paths must not be interpreted as relative local files.
        return None;
    }
    if let Some((scheme, _)) = source.split_once(':') {
        let mut chars = scheme.chars();
        let has_scheme = chars.next().is_some_and(|value| value.is_ascii_alphabetic())
            && chars.all(|value| value.is_ascii_alphanumeric() || matches!(value, '+' | '-' | '.'));
        if has_scheme {
            return if scheme.eq_ignore_ascii_case("file") {
                url::Url::parse(source).ok()?.to_file_path().ok()
            } else {
                None
            };
        }
    }
    Some(PathBuf::from(source))
}

pub(crate) async fn local_hls_live_status(source: &str) -> Option<bool> {
    let path = local_file_path(source)?;
    let extension = path.extension()?;
    if !extension.eq_ignore_ascii_case("m3u8") && !extension.eq_ignore_ascii_case("m3u") {
        return None;
    }
    tauri::async_runtime::spawn_blocking(move || crate::hls::local_live_status(&path))
        .await.ok().flatten()
}

fn local_iso_path(source: &str) -> Option<PathBuf> {
    let path = if let Some(relative) = source.trim().strip_prefix("~/") {
        // Match mpv's home-directory lookup for paths typed in the address bar.
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        PathBuf::from(home).join(relative)
    } else {
        local_file_path(source)?
    };
    path.extension()?.eq_ignore_ascii_case("iso").then_some(path)
}

fn disc_image_playback_url(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let path = path.to_str()?;
    let protocol = crate::mpv::disc_image_protocol(path)?;
    // mpv reads the device path verbatim after the title separator.
    Some(format!("{protocol}://longest/{path}"))
}

fn check_local_file_presence(source: &str) -> Result<(), String> {
    let Some(path) = local_file_path(source) else {
        return Ok(());
    };
    match std::fs::metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if !path.is_absolute()
                && !source.contains(['/', '\\'])
                && path.extension().is_none_or(|extension| extension.is_empty())
            {
                Err("Invalid address. Please enter a complete media URL or choose a local file.".to_string())
            } else {
                Err("File not found. The file may have been moved or deleted.".to_string())
            }
        }
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            Err("Permission denied. The file cannot be accessed.".to_string())
        }
        Err(error) if error.kind() == ErrorKind::InvalidInput => {
            Err("The file path contains invalid characters.".to_string())
        }
        // An inaccessible file cannot be confidently described as missing.
        _ => Ok(()),
    }
}

/// Adds a diagnosis only after mpv has failed. This never gates playback requests.
pub(crate) fn source_failure_hint(source: &str) -> Option<String> {
    if let Err(message) = check_local_file_presence(source) {
        return Some(message);
    }
    let source = source.trim();
    let (scheme, payload) = source.split_once(':')?;
    let scheme = scheme.to_ascii_lowercase();
    let malformed = match scheme.as_str() {
        "http" | "https" | "rtsp" | "rtsps" | "rtmp" | "rtmps"
        | "ftp" | "ftps" | "sftp" | "smb" => {
            let authority = payload.strip_prefix("//")
                .and_then(|value| value.split(['/', '?', '#']).next());
            authority.is_none_or(|value| value.is_empty() || value.contains('\\'))
                || url::Url::parse(source).map_or(true, |value| value.host_str().is_none())
        }
        "file" => url::Url::parse(source).is_err(),
        // Device URLs and mpv-specific syntaxes are diagnosed by mpv itself.
        _ => false,
    };
    malformed.then(|| "Invalid address. Please enter a complete media URL or choose a local file.".to_string())
}

fn network_title(file_path: &str) -> Option<String> {
    let title = crate::playback_source::key::path_file_name(file_path)
        .trim()
        .to_string();
    let title = if title.is_empty() { None } else { Some(title) };
    title
}

fn network_iso_source(source: &str) -> Option<(&'static str, String)> {
    let url = url::Url::parse(source).ok()?;
    let protocol = match url.scheme() {
        "http" | "https" => "webdav",
        "smb" => "smb",
        _ => return None,
    };
    let name = percent_encoding::percent_decode_str(url.path_segments()?.next_back()?)
        .decode_utf8().ok()?.into_owned();
    Path::new(&name).extension()?.eq_ignore_ascii_case("iso").then_some((protocol, name))
}

async fn prepare_network_iso(loopback_url: Option<String>) -> Result<String, String> {
    let loopback_url = loopback_url
        .ok_or_else(|| "Could not open the network ISO through the Soia media gateway.".to_owned())?;
    prepare_loopback_iso(loopback_url).await
}

async fn prepare_loopback_iso(loopback_url: String) -> Result<String, String> {
    match crate::media_gateway::probe_network_disc_image(&loopback_url).await? {
        Some(disc) => Ok(format!("{disc}://longest/{loopback_url}")),
        None => Ok(loopback_url),
    }
}

async fn prepare_smb_source(
    open_url: &str,
    title: Option<String>,
) -> Result<PreparedPlaybackSource, String> {
    let loopback_url = crate::media_gateway::create_loopback_smb_media_url(open_url)
        .ok_or_else(|| "Could not open the SMB source through the Soia media gateway.".to_string())?;
    let (playback_url, title) = match network_iso_source(open_url) {
        Some((_, name)) => (prepare_loopback_iso(loopback_url).await?, title.or(Some(name))),
        None => (loopback_url, title),
    };

    Ok(PreparedPlaybackSource {
        playback_url,
        mpv_load_options: Vec::new(),
        command_mode: LoadCommandMode::Direct,
        title,
        is_live_playback: false,
        resolution_error: None,
        is_local_download: false,
        resolver_retry: None,
        preview: None,
    })
}

pub(crate) async fn prepare_direct_source(
    app: &tauri::AppHandle,
    url: String,
    generation: Option<u64>,
) -> Result<PreparedPlaybackSource, String> {
    if let Some((protocol, name)) = network_iso_source(&url) {
        let stream_url = crate::mpv::rewrite_network_stream_url(protocol, &url);
        let playback_url = prepare_network_iso(stream_url).await?;
        let mut prepared = prepare_direct_source_result(playback_url, Ok(None))?;
        prepared.command_mode = LoadCommandMode::Direct;
        prepared.title = Some(name);
        return Ok(prepared);
    }
    let resolution = crate::ytdlp::try_resolve(app, &url, generation).await;
    prepare_direct_source_result(url, resolution)
}

pub(crate) async fn retry_resolver_source(
    app: &tauri::AppHandle, url: String, retry: crate::ytdlp::resolver::Retry,
) -> Result<PreparedPlaybackSource, String> {
    if retry.retried() { return Err(retry.denial_message().into()); }
    let media = retry.refresh(app).await.map_err(|e| crate::ytdlp::format_failure_message(&e))?;
    prepare_direct_source_result(url, Ok(Some(media)))
}

fn prepare_direct_source_result(
    url: String,
    resolution: Result<Option<crate::ytdlp::ResolvedMedia>, String>,
) -> Result<PreparedPlaybackSource, String> {
    let (resolved_media, resolution_error) = match resolution {
        // Only extraction failures can fall back to the original page. A failed gateway
        // registration must abort playback for every resolver URL, including generic sites.
        Ok(media) => (media.map(crate::mpv::adapt_resolved_media).transpose()?, None),
        Err(error) if super::requires_extraction(&url) => return Err(error),
        // Other URLs may still point to native media, including extensionless streams.
        Err(error) => (None, Some(error)),
    };
    let (playback_url, title, is_live_playback, resolver_retry, preview) = match resolved_media {
        Some(media) => (media.url, media.title, media.is_live_playback, media.retry, media.preview),
        None => (url, None, false, None, None),
    };
    Ok(PreparedPlaybackSource {
        playback_url,
        mpv_load_options: Vec::new(),
        command_mode: LoadCommandMode::Normal,
        title,
        is_live_playback,
        resolution_error,
        is_local_download: false,
        resolver_retry,
        preview,
    })
}

async fn prepare_network_source(
    app: &tauri::AppHandle,
    protocol: &str,
    connection_id: &str,
    file_path: &str,
) -> Result<PreparedPlaybackSource, String> {
    let mut connection = crate::store::network_connection_store::find_network_connection(
        app,
        connection_id,
    )?;
    if protocol.eq_ignore_ascii_case("webdav") {
        let base_url = url::Url::parse(&crate::network::protocols::normalize_http_base_url(
            &connection.base_url,
        ))
        .map_err(|error| format!("Invalid WebDAV URL: {error}"))?;
        connection = crate::network::tls::ensure_connection_certificate(
            app,
            &connection,
            &base_url,
        )
        .await?;
    }
    let playback_url = crate::network::service::resolve_network_playback_url(
        &connection,
        Some(protocol),
        file_path,
    )?;
    let title = network_title(file_path);
    if protocol == "smb" {
        let open_url = crate::network::protocols::smb::playback_open_url(&connection, &playback_url)?;
        return prepare_smb_source(&open_url, title).await;
    }

    let username = connection.username.trim();
    let options = HttpSourceOptions {
        basic_auth: (!username.is_empty()).then(|| (username.to_owned(), connection.password)),
        tls_certificate: connection.tls_certificate_der,
        ..HttpSourceOptions::default()
    };
    let stream_url = crate::mpv::rewrite_webdav_stream_url(&playback_url, options);
    let playback_url = if network_iso_source(&playback_url).is_some() {
        prepare_network_iso(stream_url).await?
    } else {
        stream_url.ok_or_else(|| "Could not open the WebDAV source through the Soia media gateway.".to_owned())?
    };
    Ok(PreparedPlaybackSource {
        playback_url,
        mpv_load_options: Vec::new(),
        command_mode: LoadCommandMode::Direct,
        title,
        is_live_playback: false,
        resolution_error: None,
        is_local_download: false,
        resolver_retry: None,
        preview: None,
    })
}

pub(crate) enum SourceLoadTarget<'a> {
    Local,
    // Both outputs use the same verified download, or both resolve the online source.
    CastMirror(Option<&'a Path>),
}

pub(crate) async fn prepare(
    app: &tauri::AppHandle,
    source: ResolvedPlaybackSourceResult,
    generation: Option<u64>,
    target: SourceLoadTarget<'_>,
) -> Result<PreparedPlaybackSource, String> {
    match source {
        ResolvedPlaybackSourceResult::Local { file_path, .. } => {
            // Keep the original URL as the playback key and pass only the local path to mpv.
            let download = match target {
                SourceLoadTarget::Local => crate::ytdlp::downloads::find(app, &file_path, None).await.ok().flatten(),
                SourceLoadTarget::CastMirror(path) => path.map(Path::to_path_buf),
            };
            if let Some(download) = download {
                if let Some(path) = download.to_str() {
                    return Ok(PreparedPlaybackSource {
                        playback_url: path.to_owned(),
                        mpv_load_options: Vec::new(),
                        command_mode: LoadCommandMode::Direct,
                        title: None,
                        is_live_playback: false,
                        resolution_error: None,
                        is_local_download: true,
                        resolver_retry: None,
                        preview: None,
                    });
                }
            }
            let disc_url = match local_iso_path(&file_path) {
                Some(path) => {
                    tauri::async_runtime::spawn_blocking(move || disc_image_playback_url(&path))
                        .await
                        .ok()
                        .flatten()
                }
                None => None,
            };
            prepare_direct_source(app, disc_url.unwrap_or(file_path), generation).await
        }
        ResolvedPlaybackSourceResult::Webdav {
            connection_id,
            file_path,
            ..
        } => prepare_network_source(app, "webdav", &connection_id, &file_path).await,
        ResolvedPlaybackSourceResult::Dlna { resource_url, .. } => {
            prepare_direct_source(app, resource_url, generation).await
        }
        ResolvedPlaybackSourceResult::DirectSmb { open_url, .. } => {
            prepare_smb_source(&open_url, None).await
        }
        ResolvedPlaybackSourceResult::Smb {
            connection_id,
            file_path,
            ..
        } => prepare_network_source(app, "smb", &connection_id, &file_path).await,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        check_local_file_presence, disc_image_playback_url, local_file_path, local_hls_live_status, local_iso_path,
        network_iso_source, network_title, prepare_direct_source_result, source_failure_hint,
    };
    use std::path::PathBuf;

    struct TempMediaDirectory {
        path: PathBuf,
    }

    impl TempMediaDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("soia-playback-load-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempMediaDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn local_hls_follows_nested_variants_and_requires_a_complete_recording() {
        let dir = TempMediaDirectory::new();
        let root = dir.path.join("master.m3u8");
        let variants = dir.path.join("video");
        std::fs::create_dir(&variants).unwrap();
        let stream = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\n";
        std::fs::write(&root, format!("{stream}video/index.m3u8\n")).unwrap();
        std::fs::write(variants.join("index.m3u8"), format!("{stream}../short%20film.m3u8\n")).unwrap();
        let child = dir.path.join("short film.m3u8");
        let media = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n01.ts\n#EXTINF:6,\n02.ts\n";
        let file_url = url::Url::from_file_path(&root).unwrap();
        for (tags, live) in [
            ("#EXT-X-ENDLIST", false),
            ("#EXT-X-PLAYLIST-TYPE:VOD", false),
            ("#EXT-X-PLAYLIST-TYPE:EVENT", true),
            ("#EXT-X-MEDIA-SEQUENCE:900", true),
        ] {
            std::fs::write(&child, format!("{media}{tags}\n")).unwrap();
            assert_eq!(local_hls_live_status(root.to_str().unwrap()).await, Some(live), "{tags}");
            assert_eq!(local_hls_live_status(file_url.as_str()).await, Some(live), "{tags}");
        }
    }

    #[tokio::test]
    async fn local_hls_does_not_infer_vod_from_one_finished_variant() {
        let dir = TempMediaDirectory::new();
        let root = dir.path.join("master.m3u8");
        let source = root.to_str().unwrap();
        let media = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n01.ts\n";
        std::fs::write(dir.path.join("vod.m3u8"), format!("{media}#EXT-X-ENDLIST\n")).unwrap();
        std::fs::write(dir.path.join("live.m3u8"), media).unwrap();
        let stream = "#EXT-X-STREAM-INF:BANDWIDTH=128000\nvod.m3u8\n";
        for (other, expected) in [
            ("live.m3u8", Some(true)),
            ("unavailable.m3u8", None),
            ("https://media.example/channel.m3u8", None),
            ("master.m3u8", None),
        ] {
            std::fs::write(&root, format!("#EXTM3U\n{stream}#EXT-X-STREAM-INF:BANDWIDTH=256000\n{other}\n")).unwrap();
            assert_eq!(local_hls_live_status(source).await, expected, "{other}");
        }
        std::fs::write(&root, format!("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"live.m3u8\"\n{stream}")).unwrap();
        assert_eq!(local_hls_live_status(source).await, Some(true));
        std::fs::write(&root, "#EXTM3U\n#EXTINF:-1,TV\nhttps://media.example/channel.ts\n").unwrap();
        assert_eq!(local_hls_live_status(source).await, None);
    }

    #[test]
    fn youtube_pages_report_the_extractor_error_without_preparing_an_mpv_load() {
        for (source, detail) in [
            ("https://youtu.be/X0-3a2B_yZ1?t=24", "ERROR: [youtube] Sign in to confirm you're not a bot"),
            ("https://www.youtube.com/watch?v=X0-3a2B_yZ1", "ERROR: Could not read browser cookies: Permission denied"),
            ("https://youtube.com/playlist?list=PL1", "ERROR: Private video"),
        ] {
            let message = crate::ytdlp::format_failure_message(detail);
            let result = prepare_direct_source_result(source.to_string(), Err(message.clone()));
            assert_eq!(result.err(), Some(message), "{source}");
        }
    }

    #[test]
    fn failed_resolution_preserves_native_fallback_and_its_diagnostic() {
        let error = crate::ytdlp::format_failure_message("ERROR: Could not read browser cookies");
        for source in [
            "https://media.example/stream",
            "https://rr1.googlevideo.com/videoplayback?id=abc",
            "https://www.youtube.com/videoplayback?id=abc",
            "https://www.youtube.com/show/stream.m3u8",
            "https://youtu.be/live.mp4",
            "https://youtube.com.example/watch?v=X0-3a2B_yZ1",
            "https://youtube.com@other.example/watch?v=X0-3a2B_yZ1",
            "https://media.example/live?url=https://youtu.be/X0-3a2B_yZ1",
        ] {
            let prepared = prepare_direct_source_result(source.to_string(), Err(error.clone())).unwrap();
            assert_eq!(prepared.playback_url, source);
            assert_eq!(prepared.resolution_error.as_deref(), Some(error.as_str()));

            let prepared = prepare_direct_source_result(source.to_string(), Ok(None)).unwrap();
            assert_eq!(prepared.playback_url, source);
            assert!(prepared.resolution_error.is_none());
        }
    }

    #[test]
    fn a_failed_media_adapter_does_not_reopen_a_generic_webpage() {
        let media = crate::ytdlp::ResolvedMedia {
            retry: None, preview: None, streams: vec![], title: None, is_live_playback: false,
        };
        let result = prepare_direct_source_result("https://media.example/watch".into(), Ok(Some(media)));
        assert!(result.err().unwrap().contains("media gateway"));
    }

    #[test]
    fn local_yt_dlp_retains_its_direct_fallback_when_a_stream_cannot_be_registered() {
        let url = "rtmp://media.example/live";
        let media = crate::ytdlp::ResolvedMedia {
            retry: None, preview: None, title: None, is_live_playback: true,
            streams: vec![crate::ytdlp::ResolvedStream {
                url: url.into(), headers: vec![], available_at: None, audio_fallbacks: vec![],
                resolver_track: None,
            }],
        };
        let result = prepare_direct_source_result("https://media.example/watch".into(), Ok(Some(media))).unwrap();
        assert_eq!(result.playback_url, url);
    }

    #[test]
    fn bilibili_preview_comes_from_the_resolved_media_not_the_page_url() {
        use crate::ytdlp::storyboard::PreviewSource;
        let page = "https://www.bilibili.com/video/BV1ms411Q7vw?p=4";
        for local in [true, false] {
            let media = crate::ytdlp::ResolvedMedia {
                retry: None, title: None, is_live_playback: false,
                preview: local.then(|| PreviewSource::Bilibili { bvid: "BV1ms411Q7vw".into(), part: 4 }),
                streams: vec![crate::ytdlp::ResolvedStream {
                    url: "https://media.example/stream".into(), headers: vec![], available_at: None,
                    audio_fallbacks: vec![], resolver_track: None,
                }],
            };
            let prepared = prepare_direct_source_result(page.into(), Ok(Some(media))).unwrap();
            assert_eq!(matches!(prepared.preview, Some(PreviewSource::Bilibili { bvid, part: 4 })
                if bvid == "BV1ms411Q7vw"), local);
        }
    }

    #[test]
    fn successful_resolution_keeps_the_resolved_media_without_an_error() {
        let prepared = prepare_direct_source_result("https://youtu.be/X0-3a2B_yZ1".to_string(), Ok(Some(
            crate::ytdlp::ResolvedMedia {
                retry: None,
                preview: None,
                streams: vec![crate::ytdlp::ResolvedStream {
                    url: "https://media.example/stream".to_string(),
                    headers: vec![], available_at: None, audio_fallbacks: vec![],
                    resolver_track: None,
                }],
                title: Some("Resolved media".to_string()),
                is_live_playback: true,
            },
        ))).unwrap();
        assert!(crate::media_gateway::is_loopback_media_url(&prepared.playback_url)
            || prepared.playback_url == "https://media.example/stream");
        assert_eq!(prepared.title.as_deref(), Some("Resolved media"));
        assert!(prepared.is_live_playback);
        assert!(prepared.resolution_error.is_none());
    }

    #[test]
    fn reports_a_deleted_history_file_as_missing() {
        let directory = TempMediaDirectory::new();
        let path = directory.path.join("history-video.mkv");
        std::fs::write(&path, b"media").unwrap();
        let source = path.to_str().unwrap();
        assert_eq!(check_local_file_presence(source), Ok(()));

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            check_local_file_presence(source),
            Err("File not found. The file may have been moved or deleted.".to_string()),
        );
    }

    #[test]
    fn checks_decoded_file_urls_with_spaces_and_unicode() {
        let directory = TempMediaDirectory::new();
        let path = directory.path.join("影片 100% #1.mkv");
        std::fs::write(&path, b"media").unwrap();
        let source = url::Url::from_file_path(&path).unwrap().to_string();
        let uppercase_scheme = source.replacen("file:", "FILE:", 1);
        assert_eq!(local_file_path(&source), Some(path.clone()));
        assert_eq!(local_file_path(&uppercase_scheme), Some(path.clone()));
        assert_eq!(check_local_file_presence(&source), Ok(()));

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            check_local_file_presence(&uppercase_scheme),
            Err("File not found. The file may have been moved or deleted.".to_string()),
        );
    }

    #[test]
    fn probes_only_local_iso_paths() {
        let directory = TempMediaDirectory::new();
        let path = directory.path.join("影片 100% #1.ISO");
        let file_url = url::Url::from_file_path(&path).unwrap();
        assert_eq!(local_iso_path(path.to_str().unwrap()), Some(path.clone()));
        assert_eq!(local_iso_path(file_url.as_str()), Some(path));
        assert_eq!(local_iso_path("./movie.iso"), Some(PathBuf::from("./movie.iso")));
        for source in [
            "movie.mkv",
            "https://example.invalid/movie.iso",
            "smb://example.invalid/share/movie.iso",
            "bluray://longest/movie.iso",
            "dvd://longest/movie.iso",
            "~~/movie.iso",
        ] {
            assert_eq!(local_iso_path(source), None, "{source}");
        }
    }

    #[test]
    fn leaves_unrecognized_iso_on_the_normal_playback_path() {
        let directory = TempMediaDirectory::new();
        let path = directory.path.join("data.iso");
        assert!(disc_image_playback_url(&path).is_none());
        std::fs::write(&path, b"not a video disc image").unwrap();
        assert!(disc_image_playback_url(&path).is_none());
    }

    #[test]
    fn routes_remote_iso_file_extensions_to_the_network_probe() {
        assert_eq!(network_iso_source("smb://server/share/Film%20%231.ISO"), Some(("smb", "Film #1.ISO".into())));
        assert_eq!(network_iso_source("https://dav.example/discs/DVD%2Eiso?key=x"), Some(("webdav", "DVD.iso".into())));
        for source in [
            "https://dav.example/discs/index?file=DVD.iso",
            "https://dav.example/discs/DVD.iso/",
            "file:///DVD.iso",
            "dvd://longest/DVD.iso",
        ] {
            assert_eq!(network_iso_source(source), None, "{source}");
        }
    }

    #[test]
    fn leaves_remote_and_special_sources_to_the_player() {
        let sources = [
            "http://example.invalid/missing.mp4",
            "https://example.invalid/missing.mp4",
            "http://[invalid",
            "HTTP://[",
            "content://media/external/video/42",
            "edl://%22%https://example.invalid/video",
            "av://lavfi:testsrc",
            "fd://0",
            "data:video/mp4;base64,AAAA",
            "soia-webdav://1/missing.mp4",
            "smb://server/share/missing.mp4",
            "custom+stream.v1://missing",
            "file://[invalid",
            "-",
            "~/Movies/video.mkv",
            "~~/video.mkv",
            "",
            " ",
        ];
        for source in sources {
            assert_eq!(local_file_path(source), None, "{source}");
            assert_eq!(check_local_file_presence(source), Ok(()), "{source}");
        }
        assert_eq!(
            check_local_file_presence("file:///invalid%00path.mkv"),
            Err("The file path contains invalid characters.".to_string()),
        );
    }

    #[test]
    fn diagnoses_failed_text_and_malformed_urls_without_rejecting_device_sources() {
        let missing_text = format!("soia_missing_{}", uuid::Uuid::now_v7().simple());
        assert_eq!(
            source_failure_hint(&missing_text).as_deref(),
            Some("Invalid address. Please enter a complete media URL or choose a local file."),
        );
        for source in ["http://", "https:///video.mp4", "http:example.invalid/video", "http://[invalid", "file://[invalid"] {
            assert_eq!(
                source_failure_hint(source).as_deref(),
                Some("Invalid address. Please enter a complete media URL or choose a local file."),
                "{source}",
            );
        }
        for source in ["https://example.invalid/video.mp4", "dvd://", "bluray://", "av://lavfi:testsrc", "udp://@:1234", "edl://first.mp4;second.mp4"] {
            assert_eq!(source_failure_hint(source), None, "{source}");
        }
    }

    #[test]
    fn leaves_existing_extensionless_files_to_mpv_and_reports_deleted_paths() {
        let directory = TempMediaDirectory::new();
        let path = directory.path.join("Hellotest");
        std::fs::write(&path, b"media").unwrap();
        assert_eq!(source_failure_hint(path.to_str().unwrap()), None);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            source_failure_hint(path.to_str().unwrap()).as_deref(),
            Some("File not found. The file may have been moved or deleted."),
        );
    }

    #[test]
    fn preserves_relative_file_paths_and_distinguishes_uri_schemes() {
        for source in [
            "video.mkv",
            "./Movies/影片.mkv",
            "../Movies/video.mkv",
            "Movies/part:one.mkv",
            "1clip:part.mkv",
            "video%20name.mkv",
        ] {
            assert_eq!(local_file_path(source), Some(PathBuf::from(source)), "{source}");
        }
        assert_eq!(local_file_path("  ./video.mkv  "), Some(PathBuf::from("./video.mkv")));
        assert_eq!(local_file_path("watch:later.mkv"), None);
        assert_eq!(local_file_path("custom+stream.v1:video.mkv"), None);
    }

    #[cfg(windows)]
    #[test]
    fn recognizes_native_absolute_drive_and_unc_paths() {
        for source in [
            r"C:\Movies\影片.mkv",
            "C:/Movies/video.mkv",
            r"\\server\share\video.mkv",
            r"\\?\C:\Movies\video.mkv",
        ] {
            assert_eq!(local_file_path(source), Some(PathBuf::from(source)), "{source}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn leaves_non_native_windows_paths_to_the_player() {
        for source in [
            r"C:\Movies\video.mkv",
            "C:/Movies/video.mkv",
            r"\\server\share\video.mkv",
            r"\\?\C:\Movies\video.mkv",
        ] {
            assert_eq!(local_file_path(source), None, "{source}");
            assert_eq!(check_local_file_presence(source), Ok(()), "{source}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn leaves_non_local_file_url_authorities_to_the_player() {
        let source = "file://nas.invalid/share/video.mkv";
        assert_eq!(local_file_path(source), None);
        assert_eq!(check_local_file_presence(source), Ok(()));
    }

    #[test]
    fn uses_network_file_name_as_media_title() {
        let title = network_title(
            "/shows/4K_0b51087c2ed03b86bb9ffe3fcb9f8fbc.mp4",
        );

        assert_eq!(title.as_deref(), Some("4K_0b51087c2ed03b86bb9ffe3fcb9f8fbc.mp4"));
    }
}
