use log::{info, warn};

use crate::media_gateway::{HttpSourceOptions, ProgressiveRemuxFormat};
use crate::ytdlp::{AudioFallback, CastDuration, ResolvedCastStreams};
use crate::playback_source::resolve::ResolvedPlaybackSourceResult;
use super::CastMediaDescriptor;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use url::Url;

/// A Core-only source description created before the media gateway allocates a LAN lease. It
/// keeps credentials out of frontend DTOs and prevents protocol adapters from seeing source URLs.
pub(crate) enum CastMediaSource {
    LocalFile {
        path: PathBuf,
        download_stamp: Option<String>,
    },
    Http {
        url: String,
        options: HttpSourceOptions,
    },
    Smb {
        open_url: String,
    },
    /// The experimental HLS/CMAF transport, retained for receivers which explicitly support it.
    HlsCmafStream {
        video_url: String,
        audio_url: String,
        video_headers: Vec<(String, String)>,
        audio_headers: Vec<(String, String)>,
        video_available_at: Option<i64>,
        audio_available_at: Option<i64>,
    },
    /// A direct, single-URL remux transport for DASH video/audio streams.
    ProgressiveRemuxStream {
        duration: CastDuration,
        output_format: ProgressiveRemuxFormat,
        audio_fallbacks: Vec<AudioFallback>,
        video_url: String,
        audio_url: String,
        video_options: HttpSourceOptions,
        audio_options: HttpSourceOptions,
    },
}

impl CastMediaSource {
    fn descriptor_duration(&self, playback_duration: Option<f64>) -> Option<f64> {
        let Self::ProgressiveRemuxStream { duration, .. } = self else { return playback_duration; };
        let current = playback_duration.filter(|seconds| seconds.is_finite() && *seconds > 0.0);
        match duration {
            CastDuration::Live => None,
            // mpv can measure fractional seconds even when yt-dlp rounds to whole seconds.
            CastDuration::Vod(seconds) => current.or(Some(*seconds)),
            CastDuration::Unknown => current,
        }
    }

    /// Allocates the session-scoped gateway URL only after the source has been fully resolved by
    /// Core. Neither the lease URL nor its credentials are exposed through frontend DTOs.
    pub(crate) fn create_descriptor(
        self,
        app: tauri::AppHandle,
        cast_session_id: &str,
        receiver_ip: Ipv4Addr,
        title: Option<String>,
        playback_duration: Option<f64>,
        position: f64,
    ) -> Result<CastMediaDescriptor, String> {
        let duration = self.descriptor_duration(playback_duration);
        let (url, mime_type) = match self {
            Self::LocalFile { path, download_stamp } => {
                if is_local_hls_path(&path) {
                    return Err(local_hls_not_supported_error());
                }
                (
                    crate::media_gateway::create_cast_local_file_media_url(
                        app,
                        cast_session_id,
                        receiver_ip,
                        &path,
                        download_stamp,
                    )?,
                    Some(crate::media_gateway::infer_media_mime(&path).to_string()),
                )
            }
            Self::Http { url, options } => (
                crate::media_gateway::create_cast_http_media_url(
                    app,
                    cast_session_id,
                    receiver_ip,
                    &url,
                    options,
                )?,
                infer_http_mime(&url),
            ),
            Self::Smb { open_url } => (
                crate::media_gateway::create_cast_smb_media_url(
                    app,
                    cast_session_id,
                    receiver_ip,
                    &open_url,
                )?,
                None,
            ),
            Self::HlsCmafStream {
                video_url,
                audio_url,
                video_headers,
                audio_headers,
                video_available_at,
                audio_available_at,
            } => {
                let url = crate::media_gateway::create_cast_hls_cmaf_media_url(
                    app,
                    cast_session_id,
                    receiver_ip,
                    &video_url,
                    &audio_url,
                    &video_headers,
                    &audio_headers,
                    video_available_at,
                    audio_available_at,
                )?;
                (url, Some("application/vnd.apple.mpegurl".to_string()))
            }
            Self::ProgressiveRemuxStream {
                output_format,
                audio_fallbacks,
                video_url,
                audio_url,
                video_options,
                audio_options,
                ..
            } => {
                let url = crate::media_gateway::create_cast_progressive_remux_media_url(
                    app,
                    cast_session_id,
                    receiver_ip,
                    output_format,
                    &video_url,
                    &audio_url,
                    video_options,
                    audio_options,
                    &audio_fallbacks,
                )?;
                (
                    url,
                    Some(output_format.mime_type().to_string()),
                )
            }
        };
        Ok(CastMediaDescriptor {
            url,
            title,
            mime_type,
            duration,
            position,
        })
    }
}

pub(crate) struct VerifiedDownload {
    pub path: PathBuf,
    stamp: String,
}

pub(crate) async fn verified_download(
    app: &tauri::AppHandle,
    playback_key: &str,
) -> Option<VerifiedDownload> {
    match crate::ytdlp::downloads::find_verified(app, playback_key).await {
        Ok(Some((path, stamp))) if path.to_str().is_some() => Some(VerifiedDownload { path, stamp }),
        Ok(_) => None,
        Err(_) => {
            warn!("Could not verify the downloaded video for casting, resolving the online source");
            None
        }
    }
}

pub(crate) async fn resolve(
    app: &tauri::AppHandle,
    playback_key: &str,
    download: Option<VerifiedDownload>,
) -> Result<CastMediaSource, String> {
    if let Some(download) = download {
        return Ok(CastMediaSource::LocalFile {
            path: download.path,
            download_stamp: Some(download.stamp),
        });
    }
    let source = crate::playback_source::resolve::resolve(app, playback_key).await?;
    let media_source = from_resolved(app, source)?;
    let CastMediaSource::Http {
        url,
        options: HttpSourceOptions {
            basic_auth: None,
            tls_certificate: None,
            ..
        },
    } = &media_source else {
        return Ok(media_source);
    };
    if !needs_ytdlp_resolution(url) {
        return Ok(media_source);
    }
    let streams = match crate::ytdlp::resolve_for_cast(app, url).await {
        Ok(Some(streams)) => streams,
        Ok(None) => return Ok(media_source),
        Err(error) => return Err(cast_resolution_error(&error)),
    };
    // Past this point the original URL is a webpage, not media. Falling back to it would leave the
    // receiver spinning on HTML, so a failure here is reported instead of swallowed.
    Ok(cast_source_from_streams(streams))
}

fn cast_resolution_error(error: &str) -> String {
    warn!(
        "yt-dlp source resolution failed: {}",
        crate::ytdlp::redact_error_for_log(error),
    );
    crate::ytdlp::format_failure_message(error)
}

fn needs_ytdlp_resolution(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    !crate::ytdlp::is_likely_direct_stream_url(url)
}

fn cast_source_from_streams(resolved: ResolvedCastStreams) -> CastMediaSource {
    match resolved {
        ResolvedCastStreams::Single { url, headers, available_at, public_only } => {
            info!("Serving a single muxed yt-dlp stream");
            CastMediaSource::Http {
                url,
                options: HttpSourceOptions { headers, available_at, public_only, ..HttpSourceOptions::default() },
            }
        }
        ResolvedCastStreams::VideoAudio {
            duration,
            public_only,
            audio_fallbacks,
            video_url,
            audio_url,
            video_headers,
            audio_headers,
            video_available_at,
            audio_available_at,
        } => {
            let output_format = ProgressiveRemuxFormat::selected_for_cast();
            info!(
                "Remuxing separate yt-dlp streams to progressive {}",
                match output_format {
                    ProgressiveRemuxFormat::MpegTs => "MPEG-TS",
                    ProgressiveRemuxFormat::FragmentedMp4 => "fragmented MP4",
                }
            );
            CastMediaSource::ProgressiveRemuxStream {
                duration,
                output_format,
                audio_fallbacks,
                video_url,
                audio_url,
                video_options: HttpSourceOptions {
                    headers: video_headers, available_at: video_available_at, public_only, ..Default::default()
                },
                audio_options: HttpSourceOptions {
                    headers: audio_headers, available_at: audio_available_at, public_only, ..Default::default()
                },
            }
        }
    }
}

fn from_resolved(
    app: &tauri::AppHandle,
    source: ResolvedPlaybackSourceResult,
) -> Result<CastMediaSource, String> {
    match source {
        ResolvedPlaybackSourceResult::Local { file_path, .. } => classify_direct_source(&file_path),
        ResolvedPlaybackSourceResult::Dlna { resource_url, .. } => classify_direct_source(&resource_url),
        ResolvedPlaybackSourceResult::DirectSmb { open_url, .. } => Ok(CastMediaSource::Smb { open_url }),
        ResolvedPlaybackSourceResult::Webdav {
            connection_id,
            file_path,
            ..
        } => resolve_network_source(app, "webdav", &connection_id, &file_path),
        ResolvedPlaybackSourceResult::Smb {
            connection_id,
            file_path,
            ..
        } => resolve_network_source(app, "smb", &connection_id, &file_path),
    }
}

fn resolve_network_source(
    app: &tauri::AppHandle,
    protocol: &str,
    connection_id: &str,
    file_path: &str,
) -> Result<CastMediaSource, String> {
    let connection = crate::store::network_connection_store::find_network_connection(app, connection_id)?;
    let url = crate::network::service::resolve_network_playback_url(
        &connection,
        Some(protocol),
        file_path,
    )?;
    match protocol {
        "webdav" => {
            let username = connection.username.trim();
            Ok(CastMediaSource::Http {
                url,
                options: HttpSourceOptions {
                    basic_auth: (!username.is_empty()).then(|| (username.to_owned(), connection.password)),
                    tls_certificate: connection.tls_certificate_der,
                    ..HttpSourceOptions::default()
                },
            })
        }
        "smb" => Ok(CastMediaSource::Smb {
            open_url: crate::network::protocols::smb::playback_open_url(&connection, &url)?,
        }),
        _ => Err(format!("unsupported cast network protocol: {protocol}")),
    }
}

fn classify_direct_source(value: &str) -> Result<CastMediaSource, String> {
    let trimmed = value.trim();
    // `url::Url::parse` interprets a Windows drive letter (for example,
    // `E:\\Movies\\film.mkv`) as a URI scheme (`e`). Check for drive paths
    // before attempting URL parsing so local files are not rejected as an
    // unsupported direct-cast scheme.
    if is_windows_drive_path(trimmed) {
        let path = crate::playback_source::resolve_local_media_path(trimmed)
            .ok_or_else(|| "invalid local cast media path".to_string())?;
        return local_file_source(path);
    }

    if let Ok(url) = Url::parse(trimmed) {
        return match url.scheme() {
            "http" | "https" => Ok(CastMediaSource::Http {
                url: url.to_string(),
                options: HttpSourceOptions::default(),
            }),
            "smb" => Ok(CastMediaSource::Smb {
                open_url: crate::network::protocols::smb::direct_open_url(trimmed, &url),
            }),
            "file" => local_file_source(
                url.to_file_path().map_err(|_| "invalid local file URL".to_string())?,
            ),
            scheme => Err(format!("unsupported direct cast source scheme: {scheme}")),
        };
    }
    let path = crate::playback_source::resolve_local_media_path(trimmed)
        .ok_or_else(|| "invalid local cast media path".to_string())?;
    local_file_source(path)
}

fn is_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn local_file_source(path: PathBuf) -> Result<CastMediaSource, String> {
    if is_local_hls_path(&path) {
        return Err(local_hls_not_supported_error());
    }
    Ok(CastMediaSource::LocalFile { path, download_stamp: None })
}

fn is_local_hls_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some(extension) if extension.eq_ignore_ascii_case("m3u8") || extension.eq_ignore_ascii_case("m3u")
    )
}

fn local_hls_not_supported_error() -> String {
    "local HLS casting is unavailable until restricted child-resource authorization is implemented"
        .to_string()
}

fn infer_http_mime(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let mime_type = crate::media_gateway::infer_media_mime(Path::new(parsed.path()));
    (mime_type != "application/octet-stream").then(|| mime_type.to_string())
}

#[cfg(test)]
mod tests {
    use super::{cast_resolution_error, classify_direct_source, infer_http_mime, needs_ytdlp_resolution, CastMediaSource};
    use super::{cast_source_from_streams, CastDuration, ResolvedCastStreams};

    fn remux_source(duration: CastDuration) -> CastMediaSource {
        cast_source_from_streams(ResolvedCastStreams::VideoAudio {
            duration,
            public_only: true,
            audio_fallbacks: Vec::new(),
            video_url: "https://example.invalid/video".into(),
            audio_url: "https://example.invalid/audio".into(),
            video_headers: Vec::new(),
            audio_headers: Vec::new(),
            video_available_at: None,
            audio_available_at: None,
        })
    }

    #[test]
    fn remote_remux_restricts_both_inputs_to_public_urls() {
        let CastMediaSource::ProgressiveRemuxStream { video_options, audio_options, .. } =
            remux_source(CastDuration::Unknown) else { panic!() };
        assert!(video_options.public_only && audio_options.public_only);
    }

    #[test]
    fn remux_uses_measured_duration_on_connect_and_the_new_item_duration_on_reload() {
        let first = remux_source(CastDuration::Vod(686.0));
        assert_eq!(first.descriptor_duration(Some(686.004)), Some(686.004));
        for invalid in [0.0, -1.0, f64::INFINITY, f64::NAN] {
            assert_eq!(first.descriptor_duration(Some(invalid)), Some(686.0));
        }
        let next = remux_source(CastDuration::Vod(132.5));
        assert_eq!(next.descriptor_duration(None), Some(132.5));
        let unknown = remux_source(CastDuration::Unknown);
        assert_eq!(unknown.descriptor_duration(None), None);
        assert_eq!(unknown.descriptor_duration(Some(20.75)), Some(20.75));
    }

    #[test]
    fn live_remux_never_advertises_a_sliding_playback_window_as_duration() {
        let source = remux_source(CastDuration::Live);
        assert_eq!(source.descriptor_duration(Some(600.0)), None);
        assert_eq!(source.descriptor_duration(None), None);
    }

    #[test]
    fn cast_extraction_failures_use_settings_guidance_without_raw_details() {
        let error = "ERROR: [youtube] private-id: Sign in to confirm you are not a bot. Use --cookies-from-browser. See https://user:password@example.invalid/watch?token=private";
        assert_eq!(
            cast_resolution_error(error),
            "YouTube requires sign-in verification. Configure Browser Cookies in Settings, then try again.",
        );
        let cookies = cast_resolution_error("ERROR: Could not read browser cookies: Permission denied");
        if cfg!(target_os = "macos") {
            assert!(cookies.contains("Privacy & Security > Files & Folders"));
        } else {
            assert_eq!(cookies, "Browser cookies could not be read. Check Browser Cookies in Settings, then try again.");
        }
        assert!(cast_resolution_error("yt-dlp is not configured for webpage casting")
            .contains("Settings > Video Download Tool (yt-dlp)"));
        assert_eq!(
            cast_resolution_error("yt-dlp did not return a castable stream"),
            "Unable to extract playable media from this page. Check access to the page and try again.",
        );
    }

    #[test]
    fn classifies_local_http_and_smb_sources_without_leaking_them_to_dtos() {
        assert!(matches!(
            classify_direct_source("/Movies/example.mkv").unwrap(),
            CastMediaSource::LocalFile { .. }
        ));
        assert!(matches!(
            classify_direct_source("https://media.example.test/video.mp4").unwrap(),
            CastMediaSource::Http { options, .. }
                if options.basic_auth.is_none() && options.tls_certificate.is_none() && options.headers.is_empty()
        ));
        assert!(matches!(
            classify_direct_source("smb://nas.example.test/media/video.mkv").unwrap(),
            CastMediaSource::Smb { .. }
        ));
        let error = match classify_direct_source("/Movies/playlist.m3u8") {
            Err(error) => error,
            Ok(_) => panic!("local HLS must not be cast before child-resource authorization exists"),
        };
        assert!(error.contains("restricted child-resource authorization"));
    }

    #[test]
    fn direct_smb_cast_keeps_its_own_url_credentials() {
        for (url, expected) in [
            (
                "smb://WORKGROUP;fixture:secret@nas.test/share/file.mkv",
                "smb://WORKGROUP;fixture:secret@nas.test/share/file.mkv",
            ),
            (
                "smb://fixture:@nas.test/share/file.mkv",
                "smb://fixture:@nas.test/share/file.mkv",
            ),
            (
                "SMB://DO%3BMAIN;fix@ture:pa;ss@%25@nas.test/share/folder/../file.mkv",
                "smb://DO%3BMAIN;fix%40ture:pa%3Bss%40%25@nas.test/share/file.mkv",
            ),
            (
                "smb://fixture:raw%percent=value@nas.test/share/file.mkv",
                "smb://fixture:raw%25percent%3Dvalue@nas.test/share/file.mkv",
            ),
            (
                "smb://team%3Bfixture@nas.test/share/file.mkv",
                "smb://team%3Bfixture@nas.test/share/file.mkv",
            ),
        ] {
            assert!(matches!(
                classify_direct_source(url).unwrap(),
                CastMediaSource::Smb { open_url } if open_url == expected
            ));
        }
    }

    #[test]
    fn detects_urls_needing_ytdlp_resolution() {
        assert!(needs_ytdlp_resolution("https://www.bilibili.com/video/BV1ks8n6rEWe"));
        assert!(needs_ytdlp_resolution("https://www.youtube.com/watch?v=abc123"));
        assert!(!needs_ytdlp_resolution("https://cdn.example.com/video.mp4"));
        assert!(!needs_ytdlp_resolution("https://cdn.example.com/stream.m3u8"));
        assert!(!needs_ytdlp_resolution("/local/path/video.mkv"));
    }

    #[test]
    fn infers_didl_mime_for_known_http_media_extensions() {
        assert_eq!(
            infer_http_mime("https://cdn.example.test/movie.MKV?token=redacted"),
            Some("video/x-matroska".to_string()),
        );
        assert_eq!(
            infer_http_mime("https://cdn.example.test/live/index.m3u8"),
            Some("application/vnd.apple.mpegurl".to_string()),
        );
        assert_eq!(infer_http_mime("https://cdn.example.test/media"), None);
    }
}
