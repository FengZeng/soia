use crate::logging::safe_origin;
use log::{debug, info, warn};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use url::Url;

mod bilibili_audio;
pub(crate) mod downloads;
mod error;
mod executable;
pub(crate) mod resolver;
mod settings;
pub(crate) mod storyboard;
mod youtube;

pub(crate) use error::format_failure_message;
pub(crate) use settings::{apply_runtime_settings, YtdlpFormatSettings, YtdlpSettings, YtdlpVideoCodec};
pub(crate) use youtube::YoutubePage;

const YTDLP_TIMEOUT: Duration = Duration::from_secs(60);
const YTDLP_RESOLUTION_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DIRECT_STREAM_EXTENSIONS: &[&str] = &[
    "m3u8", "mp4", "m4v", "mov", "mkv", "webm", "flv", "avi", "ts", "mp3", "m4a", "aac", "flac",
    "wav", "ogg", "opus", "m4s", "mpd", "m3u", "ism", "cmfv", "cmfa",
];

#[derive(Clone)]
struct Candidate {
    url: String,
    headers: Vec<(String, String)>,
    available_at: Option<i64>,
    format_id: Option<String>,
    protocol: Option<String>,
    resolution: Option<String>,
    score: i64,
}

#[derive(Clone)]
pub(crate) struct AudioFallback {
    pub(crate) url: Url,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) available_at: Option<i64>,
    pub(crate) expires_at: Option<i64>,
}

pub(crate) struct ResolvedStream {
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) available_at: Option<i64>,
    pub(crate) audio_fallbacks: Vec<AudioFallback>,
    pub(crate) resolver_track: Option<Arc<resolver::Track>>,
}

pub(crate) struct ResolvedMedia {
    pub(crate) retry: Option<resolver::Retry>,
    pub(crate) preview: Option<storyboard::PreviewSource>,
    pub(crate) streams: Vec<ResolvedStream>,
    pub(crate) title: Option<String>,
    pub(crate) is_live_playback: bool,
}

pub(crate) struct ResolvedPlaylistEntry {
    pub(crate) url: String,
    pub(crate) title: Option<String>,
}

pub(crate) struct ResolvedPlaylist {
    pub(crate) title: Option<String>,
    pub(crate) entries: Vec<ResolvedPlaylistEntry>,
}

fn configured_binary(settings: &YtdlpSettings) -> Result<String, String> {
    settings.binary.path.as_ref()
        .filter(|path| !path.trim().is_empty())
        .cloned()
        .ok_or_else(|| "yt-dlp is not configured".to_string())
}

async fn run_extraction(
    ytdl_path: String,
    proxy_url: Option<String>,
    cookies_from_browser: Option<String>,
    format_selector: Option<String>,
    raw_url: String,
) -> Result<std::process::Output, String> {
    run_with_cookie_retry(cookies_from_browser, move |browser| {
        let ytdl_path = ytdl_path.clone();
        let proxy_url = proxy_url.clone();
        let format_selector = format_selector.clone();
        let raw_url = raw_url.clone();
        async move {
            tauri::async_runtime::spawn_blocking(move || {
                match format_selector {
                    Some(format) => run_ytdlp_command(&ytdl_path, proxy_url.as_deref(), browser.as_deref(), &format, &raw_url),
                    None => run_ytdlp_playlist_command(&ytdl_path, proxy_url.as_deref(), browser.as_deref(), &raw_url),
                }
            }).await.map_err(|error| format!("yt-dlp worker failed: {error}"))?
        }
    }).await
}

fn checked_output(output: std::process::Output) -> Result<std::process::Output, String> {
    if output.status.success() {
        Ok(output)
    } else {
        Err(format!(
            "yt-dlp exited with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        ))
    }
}

async fn run_with_cookie_retry<F, Fut>(
    browser: Option<String>,
    mut run: F,
) -> Result<std::process::Output, String>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<std::process::Output, String>>,
{
    let first = run(browser.clone()).await?;
    let first_error = match checked_output(first) {
        Ok(output) => return Ok(output),
        Err(error) => error,
    };
    if browser.is_none() || !error::is_cookie_read_error(&first_error) {
        return Err(first_error);
    }
    warn!("Browser cookies unavailable, retrying without cookies");
    run(None).await.and_then(checked_output).map_err(|error| {
        warn!("Anonymous retry failed reason={}", error::failure_diagnosis(&error).0);
        #[cfg(target_os = "macos")]
        let first_error = error::diagnose_cookie_directory(
            browser.as_deref().unwrap_or_default(), first_error, |path| std::fs::read_dir(path).map(drop),
        );
        format!("{first_error}\n{error}")
    })
}

fn extraction_args(
    proxy_url: Option<&str>,
    browser: Option<&str>,
    format_selector: Option<&str>,
    raw_url: &str,
) -> Vec<String> {
    let mut args: Vec<String> = ["--ignore-config", "--simulate", "--dump-single-json"]
        .into_iter().map(str::to_string).collect();
    match format_selector {
        Some(format) => args.extend(["--no-playlist".to_string(), "-f".to_string(), format.to_string()]),
        None => args.push("--flat-playlist".to_string()),
    }
    if let Some(proxy_url) = proxy_url {
        args.extend(["--proxy".to_string(), proxy_url.to_string()]);
    }
    if let Some(browser) = browser {
        args.extend(["--cookies-from-browser".to_string(), browser.to_string()]);
    }
    // Local and cast extraction must select the same part as downloads,
    // even for an older playlist with mobile or tracking URLs.
    let url = crate::playback_source::bilibili::video_key(raw_url)
        .unwrap_or_else(|| raw_url.to_string());
    args.extend(["--".to_string(), url]);
    args
}

// Begin before checking the executable so even a skipped extraction is visible.
// The player reports a fallback only if it actually submits the original URL.
async fn log_resolution<T>(
    diagnostics: Option<&crate::diagnostics::PlaybackDiagnostics>,
    kind: &'static str,
    backend: &'static str,
    raw_url: &str,
    generation: Option<u64>,
    resolve: impl std::future::Future<Output = Result<T, String>>,
    count: impl FnOnce(&T) -> usize,
) -> Result<T, String> {
    let origin = safe_origin(raw_url);
    let attempt = generation.map(|id| format!(" generation={id}")).unwrap_or_default();
    let started = Instant::now();
    info!("Resolving {kind}{attempt} origin={origin} backend={backend}");
    if let (Some(diagnostics), Some(generation)) = (diagnostics, generation) {
        diagnostics.resolving(generation, kind, backend);
    }
    let result = resolve.await;
    let elapsed_ms = started.elapsed().as_millis();
    let outcome = result.as_ref().map(count).map_err(|error| error::failure_diagnosis(error).0);
    if let (Some(diagnostics), Some(generation)) = (diagnostics, generation) {
        diagnostics.resolved(generation, kind, backend, elapsed_ms, outcome);
    }
    match &result {
        Ok(_) => {
            let unit = if kind == "playlist" { "entries" } else { "streams" };
            info!("Resolved {kind}{attempt} elapsed_ms={elapsed_ms} {unit}={} backend={backend}", outcome.unwrap_or_default());
        }
        Err(detail) => {
            let (reason, _) = error::failure_diagnosis(detail);
            let status = if reason == "not_configured" { "skipped" } else { "failed" };
            warn!("Resolution {status} kind={kind}{attempt} origin={origin} elapsed_ms={elapsed_ms} reason={reason} backend={backend}");
            debug!("Resolution detail{attempt} {}", redact_error_for_log(detail));
        }
    }
    result
}

pub(crate) async fn resolve_playlist(
    app: &AppHandle,
    raw_url: &str,
    generation: Option<u64>,
) -> Result<ResolvedPlaylist, String> {
    let settings = settings::resolve(app);
    let selected = resolver::active(app, settings.binary.path.is_some());
    let backend = match &selected {
        Ok(Some(_)) => "yt-resolver",
        Ok(None) => "local-yt-dlp",
        Err(_) => "unavailable",
    };
    let resolve = async {
        match selected? {
            Some(server) => resolver::playlist(server, raw_url).await,
            None => extract_playlist(app, raw_url, settings).await,
        }
    };
    let diagnostics = app.try_state::<crate::AppState>().map(|s| s.diagnostics.clone());
    log_resolution(diagnostics.as_deref(), "playlist", backend, raw_url, generation, resolve, |list| list.entries.len()).await
}

async fn extract_playlist(
    app: &AppHandle, raw_url: &str, settings: YtdlpSettings,
) -> Result<ResolvedPlaylist, String> {
    let ytdl_path = configured_binary(&settings)?;
    let proxy_url = crate::network::proxy::current_proxy_key(app)?;
    let output = run_extraction(
        ytdl_path, proxy_url, settings.cookies.browser, None, raw_url.to_string(),
    ).await?;

    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("yt-dlp returned invalid JSON: {error}"))?;

    let entries = extract_playlist_entries(&value);
    if entries.is_empty() {
        return Err("yt-dlp did not return any playlist entries".to_string());
    }

    let title = extract_media_title(&value);
    Ok(ResolvedPlaylist { title, entries })
}

fn run_ytdlp_playlist_command(
    ytdl_path: &str,
    proxy_url: Option<&str>,
    cookies_from_browser: Option<&str>,
    raw_url: &str,
) -> Result<std::process::Output, String> {
    let mut command = ytdlp_command(ytdl_path);
    let args = extraction_args(proxy_url, cookies_from_browser, None, raw_url);
    command.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    debug!("run {}", format_command_for_log(ytdl_path, &args));

    let mut child = command
        .spawn()
        .map_err(|error| format!("yt-dlp failed to start: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "yt-dlp stdout pipe is unavailable".to_string())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "yt-dlp stderr pipe is unavailable".to_string())?;
    let stdout_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let started_at = Instant::now();
    let deadline = Instant::now() + YTDLP_TIMEOUT;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("yt-dlp wait failed: {error}"))?
        {
            let stdout = stdout_reader
                .join()
                .map_err(|_| "yt-dlp stdout reader panicked".to_string())?
                .map_err(|error| format!("yt-dlp stdout read failed: {error}"))?;
            let stderr = stderr_reader
                .join()
                .map_err(|_| "yt-dlp stderr reader panicked".to_string())?
                .map_err(|error| format!("yt-dlp stderr read failed: {error}"))?;
            let output = std::process::Output {
                status,
                stdout,
                stderr,
            };
            debug!(
                "playlist exit status={} stdout={}B stderr={}B",
                output.status,
                output.stdout.len(),
                output.stderr.len()
            );
            return Ok(output);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            warn!(
                "playlist timed out after {:.3}s",
                started_at.elapsed().as_secs_f64()
            );
            return Err(format!(
                "yt-dlp timed out after {}s",
                YTDLP_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn extract_playlist_entries(value: &Value) -> Vec<ResolvedPlaylistEntry> {
    value
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let url = entry
                .get("url")
                .and_then(Value::as_str)
                .or_else(|| entry.get("webpage_url").and_then(Value::as_str))
                .filter(|url| !url.is_empty())?;
            let title = entry
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            Some(ResolvedPlaylistEntry {
                url: url.to_string(),
                title,
            })
        })
        .collect()
}

pub(crate) async fn try_resolve(
    app: &AppHandle,
    raw_url: &str,
    generation: Option<u64>,
) -> Result<Option<ResolvedMedia>, String> {
    if !is_http_url(raw_url) {
        return Ok(None);
    }
    if is_likely_direct_stream_url(raw_url) {
        debug!("Skipping extraction reason=direct_stream origin={}", safe_origin(raw_url));
        return Ok(None);
    }
    let settings = settings::resolve(app);
    let resolver = page_resolver(app, &settings, raw_url).await.map_err(|e| format_failure_message(&e))?;
    let backend = match &resolver {
        PageResolver::Direct => return Ok(None),
        PageResolver::Remote(_) => "yt-resolver",
        PageResolver::Local => "local-yt-dlp",
    };
    let resolve = async {
        match resolver {
            PageResolver::Remote(server) => resolver::resolve_media(server, raw_url, &settings.format).await,
            _ => extract_media(app, raw_url, settings, false).await,
        }
    };
    let diagnostics = app.try_state::<crate::AppState>().map(|s| s.diagnostics.clone());
    log_resolution(diagnostics.as_deref(), "media", backend, raw_url, generation, resolve, |media| media.streams.len())
        .await.map(Some).map_err(|detail| format_failure_message(&detail))
}

enum PageResolver { Direct, Local, Remote(resolver::Server) }

// Direct leaves the original URL with the native reader, including extensionless LAN media.
// An actual webpage must report the resolver error instead of sending HTML to the player.
async fn page_resolver(
    app: &AppHandle, settings: &YtdlpSettings, url: &str,
) -> Result<PageResolver, String> {
    let required = crate::playback_source::requires_extraction(url);
    match resolver::active(app, settings.binary.path.is_some()) {
        Err(e) if !required && e == "resolver:disabled" => Ok(PageResolver::Direct),
        Err(e) => Err(e),
        Ok(Some(_)) if !resolver::public_page(url).await => {
            if required { Err("resolver:target_forbidden".into()) } else { Ok(PageResolver::Direct) }
        }
        Ok(Some(server)) => Ok(PageResolver::Remote(server)),
        Ok(None) => Ok(PageResolver::Local),
    }
}

async fn extract_media(
    app: &AppHandle, raw_url: &str, settings: YtdlpSettings, retried: bool,
) -> Result<ResolvedMedia, String> {
    let ytdl_path = configured_binary(&settings)?;
    let proxy_url = crate::network::proxy::current_proxy_key(app)?;
    let context = CastResolutionContext::new(&settings, proxy_url.clone());
    let format_selector = settings.format.selector();
    let output = run_extraction(
        ytdl_path, proxy_url, settings.cookies.browser.clone(), Some(format_selector), raw_url.to_string(),
    ).await?;

    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("yt-dlp returned invalid JSON: {error}"))?;
    let cast_streams = select_cast_streams(raw_url, &value, &settings.format);
    if let Some(streams) = cast_streams {
        cache_cast_resolution(raw_url, &context, streams);
    } else {
        log::debug!("no cast descriptor was produced during playback resolution");
    }
    local_playback_media(raw_url, &value, settings.format, retried)
}

fn local_playback_media(
    raw_url: &str, value: &Value, prefs: YtdlpFormatSettings, retried: bool,
) -> Result<ResolvedMedia, String> {
    let mut streams = select_local_streams(raw_url, value);
    if streams.is_empty() {
        return Err("yt-dlp did not return a playable URL".to_string());
    }
    let is_live_playback = is_live_media(value);
    let extractor = value.get("extractor_key").or_else(|| value.get("extractor")).and_then(Value::as_str);
    let (retry, preview) = if is_live_playback {
        (None, None)
    } else if extractor.is_some_and(|key| key.eq_ignore_ascii_case("BiliBili")) {
        (None, bilibili_preview(raw_url, value))
    } else if let Some(YoutubePage::Video(id)) = YoutubePage::parse(raw_url) {
        let retry = resolver::Retry::local_youtube(raw_url, &mut streams, prefs, retried);
        let preview = storyboard::Storyboard::from_youtube(&id, value)
            .map(|board| storyboard::PreviewSource::Ready(Arc::new(board)));
        (Some(retry), preview)
    } else {
        (None, None)
    };
    Ok(ResolvedMedia {
        retry,
        preview,
        streams,
        title: extract_media_title(value),
        is_live_playback,
    })
}

fn bilibili_preview(raw_url: &str, value: &Value) -> Option<storyboard::PreviewSource> {
    if value.get("_type").is_some_and(|kind| kind != "video")
        || matches!(value.get("live_status").and_then(Value::as_str), Some("is_live" | "is_upcoming" | "post_live"))
    {
        return None;
    }
    let (bvid, part) = crate::playback_source::bilibili::video_identity(raw_url)?;
    // yt-dlp appends _pN to multipart IDs, including _p1 for the first part.
    let id = value.get("id")?.as_str()?;
    let matches_part = (part == 1 && id == bvid) || id == format!("{bvid}_p{part}");
    matches_part.then_some(storyboard::PreviewSource::Bilibili { bvid, part })
}

#[cfg(test)]
pub(crate) fn youtube_test_media(video: &str, audio: &str, retried: bool) -> ResolvedMedia {
    local_playback_media("https://www.youtube.com/watch?v=X0-3a2B_yZ1", &serde_json::json!({
        "requested_formats": [
            { "format_id":"299", "url":video, "protocol":"https", "vcodec":"avc1", "acodec":"none", "height":1080 },
            { "format_id":"251", "url":audio, "protocol":"https", "vcodec":"none", "acodec":"opus" }
        ]
    }), Default::default(), retried).unwrap()
}

fn select_local_streams(raw_url: &str, value: &Value) -> Vec<ResolvedStream> {
    let mut streams: Vec<_> = select_candidates(value).into_iter().map(|candidate| {
        log_selected_candidate("selected", &candidate);
        ResolvedStream {
            url: candidate.url,
            headers: candidate.headers,
            available_at: candidate.available_at,
            audio_fallbacks: Vec::new(),
            resolver_track: None,
        }
    }).collect();

    // requested_formats preserves yt-dlp's order. Only attach alternatives
    // when both halves of a split pair survived local format selection.
    if let Some(requested) = value.get("requested_formats").and_then(Value::as_array) {
        if requested.len() == 2 && streams.len() == 2 {
            for (stream, format) in streams.iter_mut().zip(requested) {
                if format_has_audio(format) && !format_has_video(format) {
                    stream.audio_fallbacks = bilibili_audio::fallbacks(raw_url, value, format);
                }
            }
        }
    }
    streams
}

/// A live window must not be advertised as the duration of a recording, even
/// when the local player reports a positive length for the buffered window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CastDuration {
    Live,
    Vod(f64),
    Unknown,
}

fn cast_duration(value: &Value) -> CastDuration {
    if value.get("is_live").and_then(Value::as_bool) == Some(true)
        || matches!(value.get("live_status").and_then(Value::as_str), Some("is_live" | "is_upcoming" | "post_live"))
    {
        return CastDuration::Live;
    }
    // Use the selected item's duration in seconds. Individual tracks and
    // fragments can describe a different interval or just part of the media.
    match value.get("duration").and_then(Value::as_f64) {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => CastDuration::Vod(seconds),
        _ => CastDuration::Unknown,
    }
}

/// Streams selected for a cast session. Receivers cannot mux DASH video and audio themselves, so
/// separate streams are reported as such and remuxed by the media gateway before they leave the app.
#[derive(Clone)]
pub(crate) enum ResolvedCastStreams {
    Single {
        url: String,
        headers: Vec<(String, String)>,
        available_at: Option<i64>,
        public_only: bool,
    },
    VideoAudio {
        duration: CastDuration,
        public_only: bool,
        video_url: String,
        audio_url: String,
        audio_fallbacks: Vec<AudioFallback>,
        video_headers: Vec<(String, String)>,
        audio_headers: Vec<(String, String)>,
        video_available_at: Option<i64>,
        audio_available_at: Option<i64>,
    },
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CastResolutionContext {
    binary_path: Option<String>,
    browser: Option<String>,
    proxy_url: Option<String>,
    format: YtdlpFormatSettings,
}

impl CastResolutionContext {
    fn new(settings: &YtdlpSettings, proxy_url: Option<String>) -> Self {
        Self {
            binary_path: settings.binary.path.clone(),
            browser: settings.cookies.browser.clone(),
            proxy_url,
            format: settings.format.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CastResolutionCacheKey {
    raw_url: String,
    context: CastResolutionContext,
}

struct CachedCastResolution {
    resolved_at: Instant,
    streams: ResolvedCastStreams,
}

static YTDLP_CAST_RESOLUTION_CACHE: OnceLock<Mutex<HashMap<CastResolutionCacheKey, CachedCastResolution>>> =
    OnceLock::new();

pub(crate) async fn resolve_for_cast(
    app: &AppHandle,
    raw_url: &str,
) -> Result<Option<ResolvedCastStreams>, String> {
    if !is_http_url(raw_url) || is_likely_direct_stream_url(raw_url) {
        return Ok(None);
    }

    let settings = settings::resolve(app);
    match page_resolver(app, &settings, raw_url).await? {
        PageResolver::Direct => return Ok(None),
        PageResolver::Remote(server) => return resolver::resolve_cast(server, raw_url, &settings.format).await.map(Some),
        PageResolver::Local => {}
    }
    let proxy_url = crate::network::proxy::current_proxy_key(app)?;
    let context = CastResolutionContext::new(&settings, proxy_url.clone());
    if let Some(streams) = cached_cast_resolution(raw_url, &context) {
        info!("Reusing cast descriptor backend=local-yt-dlp cache=client");
        log_cast_stream_selection(&streams);
        return Ok(Some(streams));
    }

    let ytdl_path = configured_binary(&settings)?;
    info!("Resolving cast streams backend=local-yt-dlp origin={}", safe_origin(raw_url));
    let format_selector = settings.format.cast_selector();
    let output = run_extraction(
        ytdl_path, proxy_url, settings.cookies.browser.clone(), Some(format_selector), raw_url.to_string(),
    ).await?;
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("yt-dlp returned invalid JSON: {error}"))?;
    let streams = select_cast_streams(raw_url, &value, &settings.format)
        .ok_or_else(|| "yt-dlp did not return a castable URL".to_string())?;
    cache_cast_resolution(raw_url, &context, streams.clone());
    log_cast_stream_selection(&streams);
    Ok(Some(streams))
}

fn log_cast_stream_selection(streams: &ResolvedCastStreams) {
    match streams {
        ResolvedCastStreams::Single { .. } => {
            info!("cast selected a combined stream");
        }
        ResolvedCastStreams::VideoAudio { .. } => {
            info!("cast selected separate video and audio streams for remuxing");
        }
    }
}

fn select_cast_streams(raw_url: &str, value: &Value, format: &YtdlpFormatSettings) -> Option<ResolvedCastStreams> {
    let top_headers = parse_headers(value.get("http_headers"));
    let requested: Vec<&Value> = value
        .get("requested_formats")
        .and_then(Value::as_array)
        .map(|formats| formats.iter().collect())
        .unwrap_or_default();
    let video_only = requested
        .iter()
        .copied()
        .find(|format| format_has_video(format) && !format_has_audio(format));
    let requested_height = video_only
        .and_then(|format| format.get("height"))
        .and_then(Value::as_u64);
    let keep_preferred_codec = video_only
        .and_then(|video| video.get("vcodec"))
        .and_then(Value::as_str)
        .is_some_and(|codec| format.video_codec.matches(codec));

    if let Some(candidate) = select_best_cast_combined_candidate(
        value,
        &top_headers,
        format,
        requested_height,
        keep_preferred_codec,
    ) {
        info!("cast prefers a compatible combined stream over remuxing");
        log_selected_candidate("cast combined stream", &candidate);
        return Some(ResolvedCastStreams::Single {
            url: candidate.url,
            headers: candidate.headers,
            available_at: candidate.available_at,
            public_only: false,
        });
    }

    let requested_audio = requested
        .iter()
        .copied()
        .find(|format| format_has_audio(format) && !format_has_video(format));
    let audio_only = requested_audio.and_then(|audio| {
        select_aac_audio_format(value)
            .or(Some(audio))
    });
    if let (Some(video), Some(audio)) = (video_only, audio_only) {
        let video_url = video.get("url").and_then(Value::as_str).filter(|url| is_http_url(url));
        let audio_url = audio.get("url").and_then(Value::as_str).filter(|url| is_http_url(url));
        if let (Some(video_url), Some(audio_url)) = (video_url, audio_url) {
            log_selected_format("cast video stream", video);
            log_selected_format("cast audio stream", audio);
            return Some(ResolvedCastStreams::VideoAudio {
                duration: cast_duration(value),
                public_only: false,
                video_url: video_url.to_string(),
                audio_url: audio_url.to_string(),
                audio_fallbacks: bilibili_audio::fallbacks(raw_url, value, audio),
                video_headers: merge_headers(
                    &top_headers,
                    &parse_headers(video.get("http_headers")),
                ),
                audio_headers: merge_headers(
                    &top_headers,
                    &parse_headers(audio.get("http_headers")),
                ),
                video_available_at: video.get("available_at").and_then(Value::as_i64),
                audio_available_at: audio.get("available_at").and_then(Value::as_i64),
            });
        }
    }

    // Some extractors (notably live HLS channels) return a fully resolved stream only
    // at the top level, without a `formats`/`requested_formats` array.  yt-dlp logs
    // these as `format_id=<top-level>` (for example protocol `m3u8_native`).  Treat
    // that URL as a single castable stream instead of rejecting it as non-castable.
    if let Some(url) = value
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| is_http_url(url))
    {
        let protocol = value
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_hls = protocol.contains("m3u8") || url.to_ascii_lowercase().contains(".m3u8");
        if is_hls {
            return Some(ResolvedCastStreams::Single {
                url: url.to_string(),
                headers: top_headers,
                available_at: value.get("available_at").and_then(Value::as_i64),
                public_only: false,
            });
        }
    }

    None
}

fn select_best_cast_combined_candidate(
    value: &Value,
    top_headers: &[(String, String)],
    format_settings: &YtdlpFormatSettings,
    requested_height: Option<u64>,
    keep_preferred_codec: bool,
) -> Option<Candidate> {
    value
        .get("formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|format| format_has_video(format) && format_has_audio(format))
        .filter(|format| {
            format
                .get("height")
                .and_then(Value::as_u64)
                .is_none_or(|height| height <= u64::from(format_settings.max_height))
        })
        .filter(|format| {
            requested_height.is_none_or(|height| {
                format.get("height").and_then(Value::as_u64) == Some(height)
            })
        })
        .filter_map(|format| {
            format_candidate(format, top_headers).map(|candidate| {
                let codec = format
                    .get("vcodec")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let prefers_codec = format_settings.video_codec.matches(codec);
                let prefers_h264 = YtdlpVideoCodec::H264.matches(codec);
                (prefers_codec, prefers_h264, candidate)
            })
        })
        .filter(|(prefers_codec, _, _)| !keep_preferred_codec || *prefers_codec)
        .max_by_key(|(prefers_codec, prefers_h264, candidate)| (*prefers_codec, *prefers_h264, candidate.score))
        .map(|(_, _, candidate)| candidate)
}

fn select_aac_audio_format(value: &Value) -> Option<&Value> {
    value
        .get("formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|format| format_has_audio(format) && !format_has_video(format))
        .filter(|format| is_aac_audio_format(format))
        .filter(|format| {
            format
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(is_http_url)
        })
        .max_by_key(|format| audio_format_score(format))
}

fn is_aac_audio_format(format: &Value) -> bool {
    let acodec = format
        .get("acodec")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ext = format
        .get("ext")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let container = format
        .get("container")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    acodec.starts_with("mp4a") || ext == "m4a" || container.starts_with("m4a")
}

fn audio_format_score(format: &Value) -> i64 {
    format
        .get("abr")
        .and_then(Value::as_f64)
        .map(|abr| (abr * 100.0) as i64)
        .unwrap_or_default()
}

fn format_has_video(format: &Value) -> bool {
    codec_name_is_present(
        &format
            .get("vcodec")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase(),
    )
}

fn format_has_audio(format: &Value) -> bool {
    codec_name_is_present(
        &format
            .get("acodec")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase(),
    )
}

fn log_selected_format(label: &str, format: &Value) {
    debug!(
        "{label} format_id={} protocol={} ext={} container={} resolution={} vcodec={} acodec={} tbr={} abr={} audio_channels={} asr={} language={}",
        format
            .get("format_id")
            .and_then(Value::as_str)
            .unwrap_or("<top-level>"),
        format
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>"),
        format
            .get("ext")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>"),
        format
            .get("container")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>"),
        format
            .get("resolution")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>"),
        format
            .get("vcodec")
            .and_then(Value::as_str)
            .unwrap_or("<none>"),
        format
            .get("acodec")
            .and_then(Value::as_str)
            .unwrap_or("<none>"),
        format_number_for_log(format, "tbr"),
        format_number_for_log(format, "abr"),
        format_number_for_log(format, "audio_channels"),
        format_number_for_log(format, "asr"),
        format
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>"),
    );
}

fn format_number_for_log(format: &Value, field: &str) -> String {
    format
        .get(field)
        .map(|value| match value {
            Value::Number(value) => value.to_string(),
            Value::String(value) => value.clone(),
            _ => "<unknown>".to_string(),
        })
        .unwrap_or_else(|| "<unknown>".to_string())
}

fn run_ytdlp_command(
    ytdl_path: &str,
    proxy_url: Option<&str>,
    cookies_from_browser: Option<&str>,
    format_selector: &str,
    raw_url: &str,
) -> Result<std::process::Output, String> {
    let mut command = ytdlp_command(ytdl_path);
    let args = extraction_args(proxy_url, cookies_from_browser, Some(format_selector), raw_url);
    command.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    debug!("run {}", format_command_for_log(ytdl_path, &args));

    let mut child = command
        .spawn()
        .map_err(|error| format!("yt-dlp failed to start: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "yt-dlp stdout pipe is unavailable".to_string())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "yt-dlp stderr pipe is unavailable".to_string())?;
    let stdout_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let started_at = Instant::now();
    let deadline = Instant::now() + YTDLP_TIMEOUT;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("yt-dlp wait failed: {error}"))?
        {
            let stdout = stdout_reader
                .join()
                .map_err(|_| "yt-dlp stdout reader panicked".to_string())?
                .map_err(|error| format!("yt-dlp stdout read failed: {error}"))?;
            let stderr = stderr_reader
                .join()
                .map_err(|_| "yt-dlp stderr reader panicked".to_string())?
                .map_err(|error| format!("yt-dlp stderr read failed: {error}"))?;
            let output = std::process::Output {
                status,
                stdout,
                stderr,
            };
            debug!(
                "exit status={} stdout={}B stderr={}B",
                output.status,
                output.stdout.len(),
                output.stderr.len()
            );
            return Ok(output);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            warn!(
                "timed out after {:.3}s",
                started_at.elapsed().as_secs_f64()
            );
            return Err(format!("yt-dlp timed out after {}s", YTDLP_TIMEOUT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ytdlp_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    hide_windows_console(&mut command);
    #[cfg(target_os = "macos")]
    command.env("PATH", executable::dependency_path());
    command
}

#[cfg(target_os = "windows")]
fn hide_windows_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(target_os = "windows"))]
fn hide_windows_console(_: &mut Command) {}

fn format_command_for_log(program: &str, args: &[String]) -> String {
    std::iter::once(shell_quote(program))
        .chain(args.iter().enumerate().map(|(index, arg)| {
            if index > 0 && args[index - 1] == "--cookies-from-browser" {
                "[redacted]".to_string()
            } else if arg.contains("://") {
                shell_quote(&safe_origin(arg))
            } else {
                shell_quote(arg)
            }
        }))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | ':' | '='))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn select_candidates(value: &Value) -> Vec<Candidate> {
    let top_headers = parse_headers(value.get("http_headers"));

    let requested_formats = select_requested_formats(value, &top_headers);
    if !requested_formats.is_empty() {
        return requested_formats;
    }

    if let Some(url) = value
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| is_http_url(url))
    {
        return vec![Candidate {
            url: url.to_string(),
            headers: top_headers,
            available_at: value.get("available_at").and_then(Value::as_i64),
            format_id: None,
            protocol: value
                .get("protocol")
                .and_then(Value::as_str)
                .map(str::to_string),
            resolution: value
                .get("resolution")
                .and_then(Value::as_str)
                .map(str::to_string),
            score: i64::MAX,
        }];
    }

    select_best_video_candidate(value, &top_headers)
        .or_else(|| select_best_combined_candidate(value, &top_headers))
        .into_iter()
        .collect()
}

fn select_requested_formats(value: &Value, top_headers: &[(String, String)]) -> Vec<Candidate> {
    value
        .get("requested_formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|format| format_candidate(format, top_headers))
        .collect()
}

fn select_best_video_candidate(value: &Value, top_headers: &[(String, String)]) -> Option<Candidate> {
    value
        .get("formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|format| format_candidate(format, &top_headers))
        .filter(|candidate| candidate.score >= 10_000_000)
        .max_by_key(|candidate| candidate.score)
}

fn select_best_combined_candidate(value: &Value, top_headers: &[(String, String)]) -> Option<Candidate> {
    value
        .get("formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|format| format_candidate(format, &top_headers))
        .filter(|candidate| candidate.score >= 3_000_000 && candidate.score < 10_000_000)
        .max_by_key(|candidate| candidate.score)
}

fn log_selected_candidate(label: &str, candidate: &Candidate) {
    debug!(
        "{label} format_id={} protocol={} resolution={} score={}",
        candidate.format_id.as_deref().unwrap_or("<top-level>"),
        candidate.protocol.as_deref().unwrap_or("<unknown>"),
        candidate.resolution.as_deref().unwrap_or("<unknown>"),
        candidate.score
    );
}

fn is_live_media(value: &Value) -> bool {
    if let Some(is_live) = value.get("is_live").and_then(Value::as_bool) {
        return is_live;
    }
    match value.get("live_status").and_then(Value::as_str) {
        Some("is_live") => true,
        // HLS is also used for recordings. Missing/unknown metadata is not evidence of live playback.
        Some("not_live" | "was_live" | "post_live" | "is_upcoming") | None => false,
        Some(_) => false,
    }
}

fn extract_media_title(value: &Value) -> Option<String> {
    value
        .get("title")
        .or_else(|| value.get("fulltitle"))
        .and_then(Value::as_str)
        .map(|title| title.trim())
        .filter(|title| !title.is_empty())
        .map(|title| title.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn format_candidate(format: &Value, top_headers: &[(String, String)]) -> Option<Candidate> {
    let url = format.get("url").and_then(Value::as_str)?;
    if !is_http_url(url) {
        return None;
    }
    if !is_playable_format(format) {
        return None;
    }

    let headers = merge_headers(top_headers, &parse_headers(format.get("http_headers")));
    Some(Candidate {
        url: url.to_string(),
        headers,
        available_at: format.get("available_at").and_then(Value::as_i64),
        format_id: format
            .get("format_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        protocol: format
            .get("protocol")
            .and_then(Value::as_str)
            .map(str::to_string),
        resolution: format
            .get("resolution")
            .and_then(Value::as_str)
            .map(str::to_string),
        score: score_format(format, url),
    })
}

fn is_playable_format(format: &Value) -> bool {
    let protocol = format
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ext = format
        .get("ext")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let vcodec = format
        .get("vcodec")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let acodec = format
        .get("acodec")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    if matches!(ext.as_str(), "mhtml" | "jpg" | "webp" | "png") {
        return false;
    }
    if matches!(protocol.as_str(), "mhtml" | "images") {
        return false;
    }
    codec_name_is_present(&vcodec) || codec_name_is_present(&acodec)
}

fn score_format(format: &Value, url: &str) -> i64 {
    let protocol = format
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ext = format
        .get("ext")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let vcodec = format
        .get("vcodec")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let acodec = format
        .get("acodec")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let height = format.get("height").and_then(Value::as_i64).unwrap_or(0);
    let tbr = format
        .get("tbr")
        .and_then(Value::as_f64)
        .map(|value| value as i64)
        .unwrap_or(0);

    let has_video = codec_name_is_present(&vcodec);
    let has_audio = codec_name_is_present(&acodec);
    let is_hls = protocol.contains("m3u8") || url.to_ascii_lowercase().contains(".m3u8");
    let is_direct_https = protocol == "https";
    let mut score = 0;
    if has_video && !has_audio {
        score += 10_000_000;
    } else if has_video && has_audio {
        score += 3_000_000;
    } else if has_audio && !has_video {
        score += 100_000;
    }

    if height > 0 && height <= 1080 {
        score += height * 10_000;
    } else if height > 1080 {
        score -= 1_000_000 + height * 1_000;
    }
    if is_direct_https {
        score += 50_000;
    } else if is_hls {
        score += 25_000;
    }
    if matches!(ext.as_str(), "mp4" | "m4a" | "webm") {
        score += 20_000;
    }
    score + height * 100 + tbr
}

fn codec_name_is_present(value: &str) -> bool {
    !value.is_empty() && value != "none"
}

fn parse_headers(value: Option<&Value>) -> Vec<(String, String)> {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|headers| headers.iter())
        .filter_map(|(name, value)| {
            value
                .as_str()
                .map(|value| (name.to_string(), value.to_string()))
        })
        .collect()
}

fn merge_headers(
    base: &[(String, String)],
    override_headers: &[(String, String)],
) -> Vec<(String, String)> {
    let mut merged = base.to_vec();
    for (name, value) in override_headers {
        if let Some((_, existing_value)) = merged
            .iter_mut()
            .find(|(existing_name, _)| existing_name.eq_ignore_ascii_case(name))
        {
            *existing_value = value.clone();
        } else {
            merged.push((name.clone(), value.clone()));
        }
    }
    merged
}

fn is_http_url(raw: &str) -> bool {
    Url::parse(raw)
        .map(|url| matches!(url.scheme(), "http" | "https"))
        .unwrap_or(false)
}

fn cache_cast_resolution(raw_url: &str, context: &CastResolutionContext, streams: ResolvedCastStreams) {
    let Ok(mut cache) = YTDLP_CAST_RESOLUTION_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    else {
        return;
    };
    cache.insert(
        CastResolutionCacheKey { raw_url: raw_url.to_string(), context: context.clone() },
        CachedCastResolution {
            resolved_at: Instant::now(),
            streams,
        },
    );
    cache.retain(|_, result| result.resolved_at.elapsed() <= YTDLP_RESOLUTION_CACHE_TTL);
}

fn cached_cast_resolution(raw_url: &str, context: &CastResolutionContext) -> Option<ResolvedCastStreams> {
    let mut cache = YTDLP_CAST_RESOLUTION_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()?;
    let key = CastResolutionCacheKey { raw_url: raw_url.to_string(), context: context.clone() };
    let result = cache.get(&key)?;
    if result.resolved_at.elapsed() > YTDLP_RESOLUTION_CACHE_TTL {
        cache.remove(&key);
        return None;
    }
    Some(result.streams.clone())
}

pub(crate) fn is_likely_direct_stream_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let path = url.path().to_ascii_lowercase();
    if path.rsplit_once('.').is_some_and(|(_, ext)| {
        DIRECT_STREAM_EXTENSIONS.contains(&ext) || crate::media_extensions::contains_extension(ext)
    }) {
        return true;
    }
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    host.ends_with(".googlevideo.com") || host.ends_with(".bilivideo.com")
        || host.ends_with(".bilivideo.cn") || path.ends_with("/videoplayback")
        || url.query_pairs().any(|(k, _)| matches!(k.to_ascii_lowercase().as_str(),
            "x-amz-signature" | "x-goog-signature" | "access_token" | "auth_key" | "signature"))
}

pub(crate) fn redact_error_for_log(detail: &str) -> std::borrow::Cow<'_, str> {
    crate::logging::sanitize(detail)
}

#[cfg(test)]
mod tests {
    use super::{
        cache_cast_resolution, cached_cast_resolution, cast_duration, format_candidate, select_candidates,
        select_cast_streams, redact_error_for_log, configured_binary, extraction_args, is_live_media,
        run_with_cookie_retry, CastDuration, CastResolutionContext, ResolvedCastStreams, YtdlpFormatSettings,
        YtdlpSettings, YtdlpVideoCodec,
    };
    use futures_util::FutureExt;
    use serde_json::json;

    fn cache_context(format: YtdlpFormatSettings) -> CastResolutionContext {
        CastResolutionContext::new(&YtdlpSettings::new(Some("yt-dlp".to_string()), None, format), None)
    }

    fn process_output(success: bool, stderr: &str) -> std::process::Output {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(if success { 0 } else { 1 << 8 })
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(if success { 0 } else { 1 })
        };
        std::process::Output { status, stdout: b"{}".to_vec(), stderr: stderr.as_bytes().to_vec() }
    }

    #[test]
    fn local_bilibili_preview_matches_the_extracted_video_and_part() {
        use super::storyboard::PreviewSource;
        for (page, id, expected) in [
            ("https://www.bilibili.com/video/BV1ms411Q7vw", "BV1ms411Q7vw", 1),
            ("https://m.bilibili.com/video/BV1ms411Q7vw?p=1", "BV1ms411Q7vw_p1", 1),
            ("https://www.bilibili.com/video/av4120229?p=4", "BV1ms411Q7vw_p4", 4),
        ] {
            let value = json!({
                "id": id, "extractor_key": "BiliBili", "_type": "video", "url": "https://example.org/video.mp4"
            });
            let media = super::local_playback_media(page, &value, Default::default(), false).unwrap();
            assert!(matches!(media.preview, Some(PreviewSource::Bilibili { bvid, part })
                if bvid == "BV1ms411Q7vw" && part == expected));
            assert!(media.retry.is_none() && media.streams[0].resolver_track.is_none());
        }
    }

    #[test]
    fn ambiguous_or_unrelated_bilibili_results_play_without_preview() {
        let page = "https://www.bilibili.com/video/BV1ms411Q7vw?p=4";
        let value = json!({
            "id": "BV1ms411Q7vw_p4", "extractor": "bilibili", "url": "https://example.org/video.mp4"
        });
        let check = |page: &str, data: &serde_json::Value| {
            let media = super::local_playback_media(page, data, Default::default(), false).unwrap();
            assert!(media.preview.is_none() && media.retry.is_none());
            assert_eq!(media.streams[0].url, "https://example.org/video.mp4");
        };
        check("https://www.example.org/video/BV1ms411Q7vw?p=4", &value);
        check("https://www.bilibili.com/bangumi/play/ep123", &value);
        for (key, replacement) in [
            ("id", json!("BV1ms411Q7vw")), ("id", json!("BV1ms411Q7vw_p3")),
            ("id", json!("BV1PY411e7J6_p4")), ("id", json!("BV1ms411Q7vw_p4_0")),
            ("extractor", json!("BiliBiliBangumi")), ("_type", json!("playlist")),
            ("_type", json!("multi_video")), ("is_live", json!(true)), ("live_status", json!("is_upcoming")),
        ] {
            let mut data = value.clone();
            data[key] = replacement;
            check(page, &data);
        }
    }

    #[test]
    fn missing_binary_produces_a_setting_diagnosis_instead_of_an_unattempted_resolution() {
        let settings = YtdlpSettings::new(None, None, YtdlpFormatSettings::default());
        let error = configured_binary(&settings).unwrap_err();
        assert!(super::format_failure_message(&error).contains("Video Download Tool (yt-dlp)"));
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn resolution_logs_distinguish_skips_failures_and_success_without_private_urls() {
        // Isolate the process-wide logger. No external executable or network is needed.
        const CHILD: &str = "SOIA_TEST_RESOLUTION_LOG";
        if std::env::var_os(CHILD).is_some() {
            crate::logging::init();
            let url = "https://user:private@video.test/watch?id=private";
            let settings = YtdlpSettings::new(None, None, YtdlpFormatSettings::default());
            let log = |kind, generation, result: Result<usize, String>| {
                let backend = if generation == Some(3) { "yt-resolver" } else { "local-yt-dlp" };
                super::log_resolution(None, kind, backend, url, generation, std::future::ready(result), |count| *count)
                    .now_or_never().unwrap()
            };
            assert!(log("media", Some(1), configured_binary(&settings).map(|_| 1)).is_err());
            assert!(log("media", Some(2), Err("yt-dlp failed to start: private".into())).is_err());
            assert!(log("playlist", None, Err("ERROR: Unsupported URL: private".into())).is_err());
            assert_eq!(log("media", Some(3), Ok(2)).unwrap(), 2);
            log::logger().flush();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ytdlp::tests::resolution_logs_distinguish_skips_failures_and_success_without_private_urls", "--nocapture"])
            .env(CHILD, "1").env("RUST_LOG", "info").output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        assert!(log.contains("[soia::ytdlp] Resolving media generation=1 origin=https://video.test"));
        assert!(log.contains("Resolution skipped kind=media generation=1"));
        assert!(log.contains("reason=not_configured"));
        assert!(log.contains("Resolution failed kind=media generation=2"));
        assert!(log.contains("reason=start_failed"));
        assert!(log.contains("reason=unsupported_url") && !log.contains("fallback="));
        assert!(log.contains("Resolved media generation=3 elapsed_ms="));
        assert!(log.contains("reason=start_failed backend=local-yt-dlp"));
        assert!(log.contains("streams=2 backend=yt-resolver"));
        assert!(!log.contains("private") && !log.contains("/watch"));
    }

    #[test]
    fn cookie_retry_preserves_the_first_failure_even_when_the_retry_cannot_complete() {
        let cookie_error = "ERROR: Could not read cookies: Permission denied";
        for retry in [
            Ok(process_output(false, "ERROR: [youtube] Sign in to confirm you're not a bot")),
            Err("yt-dlp timed out after 60s".to_string()),
            Err("yt-dlp failed to start: executable disappeared".to_string()),
        ] {
            let mut outcomes = std::collections::VecDeque::from([Ok(process_output(false, cookie_error)), retry]);
            let mut browsers = Vec::new();
            let error = run_with_cookie_retry(Some("firefox".to_string()), |browser| {
                browsers.push(browser);
                std::future::ready(outcomes.pop_front().expect("two extraction attempts"))
            }).now_or_never().unwrap().unwrap_err();
            assert!(error.contains(cookie_error));
            assert!(error.contains("Sign in") || error.contains("timed out") || error.contains("failed to start"));
            let expected = if cfg!(target_os = "macos") { "cookie_permission_denied" } else { "cookie_read_failed" };
            assert_eq!(super::error::failure_diagnosis(&error).0, expected);
            assert_eq!(browsers, [Some("firefox".to_string()), None]);
        }
    }

    #[test]
    fn successful_anonymous_retry_returns_media_but_authentication_failures_do_not_retry() {
        let mut outcomes = std::collections::VecDeque::from([
            Ok(process_output(false, "ERROR: Could not read cookies: Permission denied")),
            Ok(process_output(true, "")),
        ]);
        let mut browsers = Vec::new();
        let output = run_with_cookie_retry(Some("firefox".to_string()), |browser| {
            browsers.push(browser);
            std::future::ready(outcomes.pop_front().unwrap())
        }).now_or_never().unwrap().unwrap();
        assert!(output.status.success());
        assert_eq!(browsers, [Some("firefox".to_string()), None]);

        let mut calls = 0;
        let error = run_with_cookie_retry(Some("firefox".to_string()), |_| {
            calls += 1;
            std::future::ready(Ok(process_output(false, "ERROR: [youtube] Sign in to confirm you're not a bot. Use --cookies-from-browser")))
        }).now_or_never().unwrap().unwrap_err();
        assert_eq!(calls, 1);
        assert!(error.contains("Sign in"));
    }

    #[test]
    fn extraction_arguments_isolate_configuration_and_only_request_metadata() {
        let url = "https://example.invalid/stream?token=private";
        for format in [Some("best"), None] {
            let args = extraction_args(None, None, format, url);
            assert!(args.iter().any(|arg| arg == "--ignore-config"));
            assert!(args.iter().any(|arg| arg == "--simulate"));
            assert!(args.iter().any(|arg| arg == "--dump-single-json"));
            assert!(!args.iter().any(|arg| arg == "--cookies-from-browser" || arg == "--proxy"));
            assert_eq!(&args[args.len() - 2..], ["--", url]);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ytdlp_child_gets_the_download_helper_path_without_changing_the_parent() {
        use std::os::unix::ffi::OsStrExt;
        let original = std::env::var_os("PATH");
        let output = super::ytdlp_command("/usr/bin/printenv").arg("PATH").output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.strip_suffix(b"\n").unwrap(), super::executable::dependency_path().as_bytes());
        assert_eq!(std::env::var_os("PATH"), original);
    }

    #[cfg(unix)]
    #[test]
    fn both_extractor_processes_pass_isolation_flags_and_return_one_json_document() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("soia-ytdlp-argv-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&directory).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let _cleanup = Cleanup(directory.clone());
        let executable = directory.join("mock-ytdlp");
        std::fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nprintf '%s\\n' '{\"id\":\"offline\",\"url\":\"https://example.invalid/media\"}'\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let url = "https://example.invalid/watch?token=test";
        for format in [Some("best"), None] {
            let output = match format {
                Some(format) => super::run_ytdlp_command(executable.to_str().unwrap(), None, None, format, url),
                None => super::run_ytdlp_playlist_command(executable.to_str().unwrap(), None, None, url),
            }.unwrap();
            assert!(output.status.success());
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["id"], "offline");
            let args = std::fs::read_to_string(directory.join("mock-ytdlp.args")).unwrap();
            let args: Vec<_> = args.lines().collect();
            assert!(args.contains(&"--ignore-config"));
            assert!(args.contains(&"--simulate"));
            assert_eq!(&args[args.len() - 2..], ["--", url]);
        }
    }

    #[test]
    fn live_metadata_distinguishes_hls_recordings_from_active_broadcasts() {
        for status in ["not_live", "was_live", "post_live", "is_upcoming", "unknown"] {
            assert!(!is_live_media(&json!({ "live_status": status, "protocol": "m3u8_native", "url": "https://example.invalid/video.m3u8" })), "{status}");
        }
        assert!(!is_live_media(&json!({ "protocol": "m3u8_native", "url": "https://example.invalid/video.m3u8" })));
        assert!(is_live_media(&json!({ "is_live": true, "protocol": "https" })));
        assert!(is_live_media(&json!({ "live_status": "is_live", "protocol": "https" })));
        assert!(!is_live_media(&json!({ "is_live": false, "live_status": "is_live" })));
    }

    #[test]
    fn cast_duration_uses_only_positive_item_seconds_and_excludes_live_windows() {
        for status in ["is_live", "is_upcoming", "post_live"] {
            assert_eq!(cast_duration(&json!({ "live_status": status, "duration": 300 })), CastDuration::Live);
        }
        assert_eq!(cast_duration(&json!({ "is_live": true, "duration": 300 })), CastDuration::Live);
        assert_eq!(cast_duration(&json!({ "live_status": "was_live", "duration": 99.875 })), CastDuration::Vod(99.875));
        for duration in [json!(0), json!(-1), json!(null), json!("123.4")] {
            assert_eq!(cast_duration(&json!({ "duration": duration })), CastDuration::Unknown);
        }
        assert_eq!(cast_duration(&json!({ "duration_string": "11:12" })), CastDuration::Unknown);
    }

    #[test]
    fn cached_remux_streams_keep_each_parts_own_duration() {
        let settings = YtdlpFormatSettings::default();
        let context = cache_context(settings.clone());
        let parts = [
            ("https://example.invalid/watch/duration?p=1", Some(686.0)),
            ("https://example.invalid/watch/duration?p=2", Some(43.125)),
            ("https://example.invalid/watch/duration?p=3", None),
        ];
        for (url, seconds) in parts {
            let value = json!({
                "duration": seconds,
                "requested_formats": [
                    { "url": "https://example.invalid/video", "vcodec": "avc1", "acodec": "none", "duration": 500 },
                    { "url": "https://example.invalid/audio", "vcodec": "none", "acodec": "mp4a.40.2" }
                ]
            });
            cache_cast_resolution(url, &context, select_cast_streams(url, &value, &settings).unwrap());
        }
        for (url, seconds) in parts {
            let Some(ResolvedCastStreams::VideoAudio { duration, .. }) = cached_cast_resolution(url, &context)
                else { panic!("expected cached remux streams"); };
            assert_eq!(duration, seconds.map(CastDuration::Vod).unwrap_or(CastDuration::Unknown));
        }
    }

    #[test]
    fn command_diagnostics_hide_proxy_credentials_profiles_and_media_paths() {
        let args = extraction_args(
            Some("http://user:private@proxy.test:8080"),
            Some("firefox:private-profile"),
            Some("best"),
            "https://tv.example/live/user/private/42.ts?key=private",
        );
        let line = super::format_command_for_log("yt-dlp", &args);
        assert!(line.contains("http://proxy.test:8080"));
        assert!(line.contains("https://tv.example"));
        assert!(!line.contains("private"));
        assert!(!line.contains("/live/"));
        assert!(args.last().unwrap().contains("/live/user/private/"));
    }

    #[test]
    fn detailed_error_logs_redact_embedded_urls() {
        let detail = "ERROR: cannot fetch https://user:password@example.invalid/watch?token=private#secret\nSee https://example.invalid/help?tracking=secret for details; 详情：https://example.invalid/help?token=private\nAlso https://:empty-user-password@example.invalid/watch?token=private";
        let redacted = redact_error_for_log(detail);
        assert!(!redacted.contains("password"));
        assert!(!redacted.contains("token=private"));
        assert!(!redacted.contains("tracking=secret"));
        assert!(!redacted.contains("#secret"));
        assert!(redacted.contains("https://example.invalid"));
        assert!(!redacted.contains("/watch"));
        assert!(redacted.contains("\nSee "));
    }

    #[test]
    fn cast_prefers_combined_stream_at_requested_height() {
        let value = json!({
            "requested_formats": [
                { "format_id": "137", "url": "https://example.com/video", "vcodec": "avc1", "acodec": "none", "height": 1080 },
                { "format_id": "251", "url": "https://example.com/opus", "vcodec": "none", "acodec": "opus" }
            ],
            "formats": [
                { "format_id": "137", "url": "https://example.com/video", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 1080, "tbr": 3000 },
                { "format_id": "251", "url": "https://example.com/opus", "protocol": "https", "ext": "webm", "vcodec": "none", "acodec": "opus", "abr": 160 },
                { "format_id": "22", "url": "https://example.com/combined", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 1080, "tbr": 1800 }
            ]
        });

        let streams = select_cast_streams("https://example.com/watch", &value, &YtdlpFormatSettings::default()).expect("cast streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::Single { url, .. }
                if url == "https://example.com/combined"
        ));
    }

    #[test]
    fn cast_prefers_h264_among_combined_streams_at_requested_height() {
        let value = json!({
            "requested_formats": [
                { "format_id": "137", "url": "https://example.com/video", "vcodec": "avc1.640028", "acodec": "none", "height": 1080 },
                { "format_id": "140", "url": "https://example.com/audio", "vcodec": "none", "acodec": "mp4a.40.2" }
            ],
            "formats": [
                { "format_id": "av1", "url": "https://example.com/av1", "protocol": "https", "ext": "mp4", "vcodec": "av01.0.08M.08", "acodec": "mp4a.40.2", "height": 1080, "tbr": 5000 },
                { "format_id": "h264", "url": "https://example.com/h264", "protocol": "https", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "mp4a.40.2", "height": 1080, "tbr": 1800 }
            ]
        });

        let streams = select_cast_streams("https://example.com/watch", &value, &YtdlpFormatSettings::default()).expect("cast streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::Single { url, .. }
                if url == "https://example.com/h264"
        ));
    }

    #[test]
    fn cast_prefers_the_configured_codec_for_combined_streams() {
        let value = json!({
            "formats": [
                { "url": "https://example.com/h264", "vcodec": "avc1.640028", "acodec": "mp4a.40.2", "height": 1080, "tbr": 5000 },
                { "url": "https://example.com/h265", "vcodec": "hvc1.1.6.L120", "acodec": "mp4a.40.2", "height": 1080, "tbr": 2000 }
            ]
        });
        let settings = YtdlpFormatSettings {
            video_codec: YtdlpVideoCodec::H265,
            ..YtdlpFormatSettings::default()
        };

        let streams = select_cast_streams("https://example.com/watch", &value, &settings).expect("cast streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::Single { url, .. }
                if url == "https://example.com/h265"
        ));
    }

    #[test]
    fn cast_keeps_the_preferred_codec_when_only_separate_streams_are_available() {
        let value = json!({
            "requested_formats": [
                { "url": "https://example.com/av1", "vcodec": "av01.0.08M.08", "acodec": "none", "height": 1080 },
                { "url": "https://example.com/audio", "vcodec": "none", "acodec": "mp4a.40.2" }
            ],
            "formats": [
                { "url": "https://example.com/h264", "vcodec": "avc1.640028", "acodec": "mp4a.40.2", "height": 1080 }
            ]
        });
        let settings = YtdlpFormatSettings {
            video_codec: YtdlpVideoCodec::Av1,
            ..YtdlpFormatSettings::default()
        };

        let streams = select_cast_streams("https://example.com/watch", &value, &settings).expect("cast streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::VideoAudio { video_url, .. }
                if video_url == "https://example.com/av1"
        ));
    }

    #[test]
    fn cast_remuxes_instead_of_lowering_the_requested_resolution() {
        let value = json!({
            "requested_formats": [
                { "format_id": "137", "url": "https://example.com/video", "vcodec": "avc1", "acodec": "none", "height": 1080 },
                { "format_id": "251", "url": "https://example.com/opus", "vcodec": "none", "acodec": "opus" }
            ],
            "formats": [
                { "format_id": "137", "url": "https://example.com/video", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 1080, "tbr": 3000 },
                { "format_id": "251", "url": "https://example.com/opus", "protocol": "https", "ext": "webm", "vcodec": "none", "acodec": "opus", "abr": 160 },
                { "format_id": "22", "url": "https://example.com/combined", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a.40.2", "height": 720, "tbr": 1800 }
            ]
        });

        let streams = select_cast_streams("https://example.com/watch", &value, &YtdlpFormatSettings::default()).expect("cast streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::VideoAudio { video_url, audio_url, .. }
                if video_url == "https://example.com/video" && audio_url == "https://example.com/opus"
        ));
    }

    #[test]
    fn cast_remux_fallback_prefers_aac_audio() {
        let value = json!({
            "requested_formats": [
                { "format_id": "137", "url": "https://example.com/video", "vcodec": "avc1", "acodec": "none", "height": 1080, "available_at": 1_789_000_005 },
                { "format_id": "251", "url": "https://example.com/opus", "vcodec": "none", "acodec": "opus" }
            ],
            "formats": [
                { "format_id": "137", "url": "https://example.com/video", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 1080 },
                { "format_id": "251", "url": "https://example.com/opus", "protocol": "https", "ext": "webm", "vcodec": "none", "acodec": "opus", "abr": 160 },
                { "format_id": "140", "url": "https://example.com/aac", "protocol": "https", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128, "available_at": 1_789_000_010 }
            ]
        });

        let streams = select_cast_streams("https://example.com/watch", &value, &YtdlpFormatSettings::default()).expect("cast streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::VideoAudio {
                public_only: false,
                video_url,
                audio_url,
                video_available_at,
                audio_available_at,
                ..
            } if video_url == "https://example.com/video"
                && audio_url == "https://example.com/aac"
                && video_available_at == Some(1_789_000_005)
                && audio_available_at == Some(1_789_000_010)
        ));
    }

    #[test]
    fn cast_accepts_top_level_hls_stream() {
        let value = json!({
            "url": "https://cdn.example.com/live/main.m3u8",
            "protocol": "m3u8_native",
            "http_headers": { "User-Agent": "test-agent" }
        });

        let streams = select_cast_streams("https://example.com/watch", &value, &YtdlpFormatSettings {
            max_height: 2160,
            ..YtdlpFormatSettings::default()
        }).expect("cast streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::Single { url, headers, .. }
                if url == "https://cdn.example.com/live/main.m3u8"
                    && headers.iter().any(|(name, value)| name == "User-Agent" && value == "test-agent")
        ));
    }

    #[test]
    fn cache_keeps_only_the_structured_cast_descriptor() {
        let raw_url = "https://example.com/watch/cache-test";
        cache_cast_resolution(
            raw_url,
            &cache_context(YtdlpFormatSettings::default()),
            ResolvedCastStreams::Single {
                available_at: None, public_only: false,
                url: "https://cdn.example.com/stream".to_string(),
                headers: vec![("User-Agent".to_string(), "test".to_string())],
            },
        );

        let streams = cached_cast_resolution(raw_url, &cache_context(YtdlpFormatSettings::default())).expect("cached streams");
        assert!(matches!(
            streams,
            ResolvedCastStreams::Single { url, headers, .. }
                if url == "https://cdn.example.com/stream" && headers.len() == 1
        ));
    }

    #[test]
    fn cast_cache_does_not_reuse_streams_for_different_format_preferences() {
        let raw_url = "https://example.com/watch/format-cache-test";
        let settings = YtdlpFormatSettings::default();
        cache_cast_resolution(
            raw_url,
            &cache_context(settings.clone()),
            ResolvedCastStreams::Single {
                available_at: None, public_only: false,
                url: "https://example.com/h264".to_string(),
                headers: Vec::new(),
            },
        );

        let changed_codec = YtdlpFormatSettings {
            video_codec: YtdlpVideoCodec::Av1,
            ..settings.clone()
        };
        let changed_resolution = YtdlpFormatSettings {
            max_height: 720,
            ..settings.clone()
        };
        assert!(cached_cast_resolution(raw_url, &cache_context(changed_codec)).is_none());
        assert!(cached_cast_resolution(raw_url, &cache_context(changed_resolution)).is_none());
        assert!(cached_cast_resolution(raw_url, &cache_context(settings)).is_some());
    }

    #[test]
    fn cast_cache_keys_include_binary_browser_and_proxy_even_for_late_old_results() {
        let raw_url = "https://example.invalid/watch/context-cache-test";
        let original = CastResolutionContext::new(&YtdlpSettings::new(
            Some("yt-dlp-original".to_string()), Some("firefox".to_string()), YtdlpFormatSettings::default(),
        ), Some("http://proxy-a.invalid:8080".to_string()));
        let descriptor = |url: &str| ResolvedCastStreams::Single { url: url.to_string(), headers: Vec::new(), available_at: None, public_only: false };
        cache_cast_resolution(raw_url, &original, descriptor("https://media.invalid/original"));
        let changed_binary = CastResolutionContext { binary_path: Some("yt-dlp-updated".to_string()), ..original.clone() };
        let removed_binary = CastResolutionContext { binary_path: None, ..original.clone() };
        let changed_browser = CastResolutionContext { browser: Some("chrome".to_string()), ..original.clone() };
        let disabled_browser = CastResolutionContext { browser: None, ..original.clone() };
        let changed_proxy = CastResolutionContext { proxy_url: Some("http://proxy-b.invalid:8080".to_string()), ..original.clone() };
        for context in [changed_binary, removed_binary, changed_browser, disabled_browser, changed_proxy.clone()] {
            assert!(cached_cast_resolution(raw_url, &context).is_none());
        }
        cache_cast_resolution(raw_url, &changed_proxy, descriptor("https://media.invalid/new-proxy"));
        // An extraction that started with the previous settings can finish after the change.
        cache_cast_resolution(raw_url, &original, descriptor("https://media.invalid/late-original"));
        assert!(matches!(
            cached_cast_resolution(raw_url, &changed_proxy),
            Some(ResolvedCastStreams::Single { url, .. }) if url == "https://media.invalid/new-proxy"
        ));
    }

    #[test]
    fn format_candidate_preserves_ytdlp_source_availability_time() {
        let format = json!({
            "format_id": "137",
            "url": "https://example.com/video",
            "protocol": "https",
            "ext": "mp4",
            "vcodec": "avc1",
            "acodec": "none",
            "height": 1080,
            "available_at": 1_789_000_005,
        });
        let candidate = format_candidate(&format, &[]).expect("playable candidate");
        assert_eq!(candidate.available_at, Some(1_789_000_005));
    }

    #[test]
    fn local_retry_only_tracks_youtube_recordings_and_resets_on_reopen() {
        for (url, live) in [
            ("https://youtu.be/X0-3a2B_yZ1", true),
            ("https://www.youtube.com/playlist?list=PL1", false),
            ("https://www.youtube.com.example/watch?v=test", false),
            ("https://example.org/watch", false),
        ] {
            let value = json!({"url":"https://example.org/stream", "is_live":live});
            let media = super::local_playback_media(url, &value, Default::default(), false).unwrap();
            assert!(media.retry.is_none() && media.streams[0].resolver_track.is_none());
        }

        let load = |retried| super::youtube_test_media("https://example.org/v", "https://example.org/a", retried);
        let first = load(false);
        let retry = first.retry.unwrap();
        assert!(!retry.is_remote() && !retry.retried());
        let status = retry.youtube_attempt().unwrap();
        let track = |i: usize| first.streams[i].resolver_track.as_ref().unwrap();
        for code in [200, 206, 404, 416, 500] { track(0).final_status(code); }
        assert!(!retry.was_denied());
        track(1).final_status(403);
        assert_eq!(status.denial_status(), Some(403));

        let refreshed = load(true);
        track(0).final_status(410);
        assert_eq!(status.denial_status(), Some(403));
        let retry = refreshed.retry.unwrap();
        assert!(!retry.was_denied() && retry.retried());
        refreshed.streams[0].resolver_track.as_ref().unwrap().final_status(401);
        assert!(retry.was_denied() && retry.retried());
        let reopened = load(false).retry.unwrap();
        assert!(!reopened.retried() && !reopened.was_denied());
    }

    #[test]
    fn requested_formats_remain_separate_resolved_streams() {
        let value = json!({
            "requested_formats": [
                { "format_id": "137", "url": "https://example.com/video", "protocol": "https", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "height": 1080 },
                { "format_id": "251", "url": "https://example.com/audio", "protocol": "https", "ext": "webm", "vcodec": "none", "acodec": "opus" }
            ]
        });

        let streams = select_candidates(&value);
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].url, "https://example.com/video");
        assert_eq!(streams[1].url, "https://example.com/audio");
    }
}
