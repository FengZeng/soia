//! Receiver-bound LAN URLs and cast sessions. Each lease owns the primary
//! source and its playlist children. Shutdown runs outside the registry lock.
use super::backends::{
    self, HlsCmafMediaSourceBackend, HttpMediaSourceBackend, LocalFileMediaSourceBackend,
    SmbMediaSourceBackend,
};
use super::http::parse_http_url;
use super::lease::{CastMediaLease, CastMediaLeaseRegistry};
use super::listener::start_lan_listener;
use super::registry::{register_cast_media_source, remove_media_sources, with_media_sources};
use super::smb::smb_media_origin;
use super::{
    create_ffmpeg_avio_input, new_download_speed_meter, HttpSourceOptions, MediaSourceBackend,
    ProgressiveRemuxFormat,
};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::AppHandle;

const CAST_MEDIA_LEASE_TTL: Duration = Duration::from_secs(2 * 60 * 60);

static CAST_MEDIA_LEASES: OnceLock<Mutex<CastMediaLeaseRegistry>> = OnceLock::new();

#[derive(Clone)]
pub(super) struct CastMediaEndpoint {
    pub(super) public_base_url: String,
    pub(super) lease_token: String,
}

/// Registers an HTTP(S) source for one receiver and returns an opaque LAN URL. This endpoint is
/// intentionally not a general-purpose URL proxy: the source is fixed before the lease exists.
pub(crate) fn create_cast_http_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    source_url: &str,
    options: HttpSourceOptions,
) -> Result<String, String> {
    let source_url = parse_http_url(source_url)
        .ok_or_else(|| "cast media gateway only accepts HTTP(S) media sources".to_string())?;
    create_cast_media_url_for_backend(
        app_handle,
        session_id,
        receiver_ip,
        |endpoint| Arc::new(HttpMediaSourceBackend::for_cast(source_url, endpoint, options)),
    )
}

/// Creates a LAN URL for one pre-validated local video file. The request path can never select a
/// different file; the only file path remains encapsulated by the backend instance.
pub(crate) fn create_cast_local_file_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    file_path: &Path,
    download_stamp: Option<String>,
) -> Result<String, String> {
    let backend = LocalFileMediaSourceBackend::new_checked(file_path, download_stamp)?;
    create_cast_media_url_for_backend(app_handle, session_id, receiver_ip, move |_| Arc::new(backend))
}

pub(crate) fn create_cast_hls_cmaf_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    video_url: &str,
    audio_url: &str,
    video_headers: &[(String, String)],
    audio_headers: &[(String, String)],
    video_available_at: Option<i64>,
    audio_available_at: Option<i64>,
) -> Result<String, String> {
    if parse_http_url(video_url).is_none() || parse_http_url(audio_url).is_none() {
        return Err("cast CMAF source URLs must be HTTP(S)".to_string());
    }
    let download_speed_meter = new_download_speed_meter();
    let video_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        video_url,
        HttpSourceOptions { headers: video_headers.to_vec(), available_at: video_available_at, ..Default::default() },
        download_speed_meter.clone(),
    )?;
    let audio_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        audio_url,
        HttpSourceOptions { headers: audio_headers.to_vec(), available_at: audio_available_at, ..Default::default() },
        download_speed_meter.clone(),
    )?;
    let session = backends::HlsCmafSession::new(
        video_url.to_string(),
        video_input,
        audio_input,
        download_speed_meter,
    )?;
    create_cast_media_url_for_backend(app_handle, session_id, receiver_ip, move |endpoint| {
        Arc::new(HlsCmafMediaSourceBackend::new(session, endpoint))
    })
}

pub(crate) fn create_cast_progressive_remux_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    output_format: ProgressiveRemuxFormat,
    video_url: &str,
    audio_url: &str,
    video_options: HttpSourceOptions,
    audio_options: HttpSourceOptions,
    audio_fallbacks: &[crate::ytdlp::AudioFallback],
) -> Result<String, String> {
    if parse_http_url(video_url).is_none() || parse_http_url(audio_url).is_none() {
        return Err("cast progressive remux source URLs must be HTTP(S)".to_string());
    }
    let download_speed_meter = new_download_speed_meter();
    let video_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        video_url,
        video_options,
        download_speed_meter.clone(),
    )?;
    let audio_input = create_ffmpeg_avio_input(
        app_handle.clone(),
        audio_url,
        audio_options,
        download_speed_meter.clone(),
    )?.with_audio_fallbacks(audio_fallbacks);
    let backend = backends::ProgressiveRemuxBackend::new(
        output_format,
        video_url.to_string(),
        video_input,
        audio_input,
        download_speed_meter,
    );
    create_cast_media_url_for_backend(app_handle, session_id, receiver_ip, move |_| {
        Arc::new(backend)
    })
}

pub(crate) fn create_cast_smb_media_url(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    open_url: &str,
) -> Result<String, String> {
    let origin = smb_media_origin(open_url)
        .ok_or_else(|| "cast media gateway only accepts SMB media sources".to_string())?;
    create_cast_media_url_for_backend(
        app_handle,
        session_id,
        receiver_ip,
        move |_| Arc::new(SmbMediaSourceBackend::new(origin, open_url.to_string(), false)),
    )
}

fn create_cast_media_url_for_backend<F>(
    app_handle: AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    create_backend: F,
) -> Result<String, String>
where
    F: FnOnce(CastMediaEndpoint) -> Arc<dyn MediaSourceBackend>,
{
    cleanup_expired_cast_media_leases();
    let port = match start_lan_listener(app_handle) {
        Ok(port) => port,
        Err(error) => return Err(error),
    };
    let local_ip = match crate::network::local_address::local_ipv4_for_target(receiver_ip) {
        Ok(ip) => ip,
        Err(error) => return Err(error),
    };
    let endpoint = CastMediaEndpoint {
        public_base_url: format!("http://{local_ip}:{port}"),
        lease_token: uuid::Uuid::new_v4().to_string(),
    };
    let source_id = register_cast_media_source(create_backend(endpoint.clone()))
        .ok_or_else(|| "failed to register cast media source".to_string())?;
    let lease = CastMediaLease::new_with_token(
        endpoint.lease_token,
        session_id.to_string(),
        source_id.clone(),
        IpAddr::V4(receiver_ip),
        CAST_MEDIA_LEASE_TTL,
    );
    let media_path = lease.media_path();
    let registration = cast_media_leases()
        .lock()
        .map_err(|error| error.to_string())
        .and_then(|mut leases| leases.insert(lease));
    if let Err(error) = registration {
        remove_media_sources(vec![source_id]);
        return Err(error);
    }
    Ok(format!("{}{media_path}", endpoint.public_base_url))
}

/// Only Core can confirm that the receiver is still playing or holding this session.
/// A single GET can span the original deadline, and a paused renderer may make no requests.
pub(crate) fn renew_cast_media_session(session_id: &str) {
    if let Ok(mut leases) = cast_media_leases().lock() {
        leases.renew_session(session_id, Instant::now());
    }
}

/// Revokes every LAN URL and source backend belonging to a cast session.
pub(crate) fn revoke_cast_media_session(session_id: &str) {
    let revoked = cast_media_leases()
        .lock()
        .map(|mut leases| leases.revoke_session(session_id))
        .unwrap_or_default();
    release_cast_media_leases(revoked);
}

/// Observes completed byte delivery for the active lease's primary local MP4 source.
/// The token changes when a new GET begins and can be checked against later observations.
pub(crate) fn cast_local_file_tail_delivery(session_id: &str) -> Option<u64> {
    primary_delivery(session_id, |backend| backend.local_file_tail_delivery())
}

/// The most recent complete progressive GET and its common audio/video tail in microseconds.
/// Socket delivery alone does not mean the receiver has played that far.
pub(crate) fn cast_remux_tail_delivery(session_id: &str) -> Option<(u64, i64)> {
    primary_delivery(session_id, |backend| backend.remux_tail_delivery())
}

/// The latest whole-stream GET whose producer failed, while its lease is still active.
/// A new GET invalidates this ID even if it never writes a packet.
pub(crate) fn cast_remux_failure(session_id: &str) -> Option<u64> {
    primary_delivery(session_id, |backend| backend.remux_failure())
}

fn primary_delivery<T>(session_id: &str, read: impl FnOnce(&dyn MediaSourceBackend) -> Option<T>) -> Option<T> {
    let source_id = cast_media_leases().lock().ok()?.active_primary_source(session_id)?.to_owned();
    let backend = with_media_sources(|sources| sources.get(&source_id))?;
    let delivery = read(backend.as_ref())?;
    let leases = cast_media_leases().lock().ok()?;
    (leases.active_primary_source(session_id)? == source_id).then_some(delivery)
}

fn release_cast_media_leases(leases: impl IntoIterator<Item = CastMediaLease>) {
    let source_ids = leases
        .into_iter()
        .flat_map(|lease| lease.source_ids().to_vec())
        .collect::<Vec<_>>();
    remove_media_sources(source_ids);
}

pub(super) fn cleanup_expired_cast_media_leases() {
    let expired = cast_media_leases()
        .lock()
        .map(|mut leases| leases.purge_expired(Instant::now()))
        .unwrap_or_default();
    release_cast_media_leases(expired);
}

pub(super) fn cast_media_leases() -> &'static Mutex<CastMediaLeaseRegistry> {
    CAST_MEDIA_LEASES.get_or_init(|| Mutex::new(CastMediaLeaseRegistry::new()))
}
