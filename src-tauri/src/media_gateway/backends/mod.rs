mod cmaf;
mod http;
mod local;
mod remux;
mod smb;

pub(super) use cmaf::HlsCmafMediaSourceBackend;
pub(super) use http::HttpMediaSourceBackend;
pub(crate) use local::infer_media_mime;
pub(super) use local::LocalFileMediaSourceBackend;
pub(crate) use remux::ProgressiveRemuxFormat;
pub(super) use remux::{HlsCmafSession, ProgressiveRemuxBackend};
pub(super) use smb::SmbMediaSourceBackend;

use super::DownloadSpeedMeterHandle;
use futures_util::future::BoxFuture;
use tauri::AppHandle;
use tokio::net::TcpStream;

pub(crate) trait MediaSourceBackend: Send + Sync {
    fn label(&self) -> &'static str;

    fn origin(&self) -> &str;

    fn matches_loopback_smb_source(&self, _origin: &str, _open_url: &str) -> bool {
        false
    }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle;

    fn youtube_track(&self) -> Option<&'static str> { None }

    /// Loopback URLs published in the most recent successful playlist response.
    fn playlist_children(&self) -> Vec<String> { Vec::new() }

    fn hls_live_status(&self) -> Option<bool> { None }

    fn local_file_tail_delivery(&self) -> Option<u64> { None }

    fn remux_tail_delivery(&self) -> Option<(u64, i64)> { None }

    fn remux_failure(&self) -> Option<u64> { None }

    fn shutdown(&self) {}

    fn handle<'a>(
        &'a self,
        app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>>;
}
