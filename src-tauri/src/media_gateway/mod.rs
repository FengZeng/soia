//! Media access for playback, local probes and casting.
//!
//! HTTP (including WebDAV) and SMB readers own their upstream state. Loopback
//! URLs and receiver-bound cast URLs expose backends through separate routes.
//! Only the playback module selects meters for the active player. FFmpeg AVIO
//! reads HTTP directly, without starting a listener.

mod avio;
mod backends;
mod cast;
mod disc_image;
mod http;
mod lease;
mod listener;
mod local_file_delivery;
mod loopback;
mod metrics;
mod playback;
mod preview;
mod range;
mod registry;
mod router;
mod smb;
mod wire;

pub(crate) use avio::{create_ffmpeg_avio_input, FfmpegAvioInput, RemuxReader};
pub(crate) use backends::{infer_media_mime, MediaSourceBackend, ProgressiveRemuxFormat};
pub(crate) use cast::{
    cast_local_file_tail_delivery, cast_remux_failure, cast_remux_tail_delivery,
    create_cast_hls_cmaf_media_url, create_cast_http_media_url,
    create_cast_local_file_media_url, create_cast_progressive_remux_media_url,
    create_cast_smb_media_url, renew_cast_media_session, revoke_cast_media_session,
};
pub(crate) use disc_image::probe_network_disc_image;
pub(crate) use http::client::UPSTREAM_READ_TIMEOUT;
pub(crate) use http::request::{send_blocking_http_request, HttpRequestError};
pub(crate) use http::{HttpSourceOptions, HttpUpstream};
pub(crate) use listener::start_loopback_listener;
pub(crate) use loopback::{
    create_loopback_http_media_url, create_loopback_http_media_url_with_options,
    create_loopback_https_media_url, create_loopback_media_urls,
    create_loopback_smb_media_url, is_loopback_media_url,
};
pub(crate) use metrics::{new_download_speed_meter, DownloadSpeedMeter, DownloadSpeedMeterHandle};
pub(crate) use playback::*;
pub(crate) use preview::fetch_preview_sheet;
pub(crate) use range::{is_identity_content_encoding, parse_content_range, set_parallel_range_enabled, strong_etag};

pub(crate) type ProxyHeaders = Vec<(String, String)>;

#[cfg(test)]
#[path = "tests/local_cast.rs"]
mod local_cast_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{register_failed_remux_for_test, loopback_for_test};
