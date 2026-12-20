use super::MediaSourceBackend;
use crate::media_gateway::local_file_delivery::{mp4_payload_bounds, LocalFileDelivery, LocalFileGet};
use crate::media_gateway::metrics::DownloadSpeedRecorder;
use crate::media_gateway::range::parse_single_byte_range;
use crate::media_gateway::wire::write_response;
use crate::media_gateway::{DownloadSpeedMeter, DownloadSpeedMeterHandle};
use futures_util::future::BoxFuture;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const LOCAL_FILE_READ_CHUNK_BYTES: usize = 256 * 1024;

/// Read-only backend for one already-resolved local file. It never accepts a path from an HTTP
/// request and opens a separate file handle per request, so concurrent Range reads do not share a
/// seek cursor.
pub(in crate::media_gateway) struct LocalFileMediaSourceBackend {
    path: PathBuf,
    origin_label: String,
    file_size: u64,
    download_stamp: Option<String>,
    download_speed_meter: DownloadSpeedMeterHandle,
    delivery: LocalFileDelivery,
}

impl LocalFileMediaSourceBackend {
    pub(in crate::media_gateway) fn new(path: &Path) -> Result<Self, String> {
        Self::new_checked(path, None)
    }

    pub(in crate::media_gateway) fn new_checked(path: &Path, download_stamp: Option<String>) -> Result<Self, String> {
        let path = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
        let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("cast local media source is not a regular file".to_string());
        }
        Self::check_download_stamp(download_stamp.as_deref(), &metadata)?;
        let origin_label = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(|name| format!("file:{name}"))
            .unwrap_or_else(|| "file:<unnamed>".to_string());
        Ok(Self {
            path,
            origin_label,
            file_size: metadata.len(),
            download_stamp,
            download_speed_meter: Arc::new(Mutex::new(DownloadSpeedMeter::default())),
            delivery: LocalFileDelivery::default(),
        })
    }

    fn check_download_stamp(expected: Option<&str>, metadata: &std::fs::Metadata) -> Result<(), String> {
        if expected.is_some() && crate::store::file_stamp::file_stamp(metadata).as_deref() != expected {
            return Err("cast download changed since it was saved".to_string());
        }
        Ok(())
    }

    fn validate_file_state(&self) -> Result<(), String> {
        let metadata = std::fs::metadata(&self.path)
            .map_err(|_| "cast local media file is no longer available".to_string())?;
        if !metadata.is_file() || metadata.len() != self.file_size {
            return Err("cast local media file changed during the cast session".to_string());
        }
        Self::check_download_stamp(self.download_stamp.as_deref(), &metadata)
    }

    async fn handle_local_file(
        &self,
        stream: &mut TcpStream,
        method: &str,
        range: Option<&str>,
        mut delivery: Option<LocalFileGet<'_>>,
    ) -> Result<(), String> {
        self.validate_file_state()?;
        let (status, reason, start, content_length, content_range) = match range {
            None => (200, "OK", 0, self.file_size, None),
            Some(range) => match parse_single_byte_range(range, self.file_size) {
                Some((start, end)) => (
                    206,
                    "Partial Content",
                    start,
                    end.saturating_sub(start).saturating_add(1),
                    Some(format!("bytes {start}-{end}/{}", self.file_size)),
                ),
                None => {
                    write_response(
                        stream,
                        416,
                        "Range Not Satisfiable",
                        infer_media_mime(&self.path),
                        Some(0),
                        Some(&format!("bytes */{}", self.file_size)),
                        Some("bytes"),
                    )
                    .await?;
                    return Ok(());
                }
            },
        };
        write_response(
            stream,
            status,
            reason,
            infer_media_mime(&self.path),
            Some(content_length),
            content_range.as_deref(),
            Some("bytes"),
        )
        .await?;
        if method == "HEAD" || content_length == 0 {
            return Ok(());
        }

        let path = self.path.clone();
        let stamp = self.download_stamp.clone();
        let mut file = tauri::async_runtime::spawn_blocking(move || -> Result<File, String> {
            let mut file = File::open(path).map_err(|error| error.to_string())?;
            // A Range request may reopen a path replaced after the initial check.
            if stamp.is_some() {
                let metadata = file.metadata().map_err(|error| error.to_string())?;
                Self::check_download_stamp(stamp.as_deref(), &metadata)?;
            }
            file.seek(SeekFrom::Start(start)).map_err(|error| error.to_string())?;
            Ok(file)
        })
        .await
        .map_err(|error| format!("local file open task failed: {error}"))??;
        let mut remaining = content_length;
        let recorder = DownloadSpeedRecorder::new(self.download_speed_meter.clone());
        while remaining > 0 {
            let read_len = remaining.min(LOCAL_FILE_READ_CHUNK_BYTES as u64) as usize;
            let read_started_at = Instant::now();
            let (next_file, bytes) = tauri::async_runtime::spawn_blocking(move || -> Result<(File, Vec<u8>), String> {
                let mut bytes = vec![0; read_len];
                let read = file.read(&mut bytes).map_err(|error| error.to_string())?;
                bytes.truncate(read);
                Ok((file, bytes))
            })
            .await
            .map_err(|error| format!("local file read task failed: {error}"))??;
            file = next_file;
            if bytes.is_empty() {
                return Err("cast local media file was truncated during streaming".to_string());
            }
            recorder.record_transfer(bytes.len(), read_started_at, Instant::now());
            stream.write_all(&bytes).await.map_err(|error| error.to_string())?;
            remaining = remaining.saturating_sub(bytes.len() as u64);
        }
        if let Some(delivery) = delivery.as_mut() {
            let file_size = self.file_size;
            if start + content_length == file_size
                && self.path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
            {
                let covered_payload = tauri::async_runtime::spawn_blocking(move || {
                    file.metadata().is_ok_and(|metadata| metadata.len() == file_size)
                        && mp4_payload_bounds(&mut file, file_size).is_some_and(|payload| start <= payload.start)
                }).await.unwrap_or(false);
                if covered_payload {
                    delivery.mark_tail_complete();
                }
            }
        }
        Ok(())
    }
}

impl MediaSourceBackend for LocalFileMediaSourceBackend {
    fn label(&self) -> &'static str { "local-file" }

    fn origin(&self) -> &str { &self.origin_label }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle { &self.download_speed_meter }

    fn local_file_tail_delivery(&self) -> Option<u64> { self.delivery.completed_tail() }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        let delivery = (method == "GET").then(|| self.delivery.begin_get());
        Box::pin(self.handle_local_file(stream, method, range, delivery))
    }
}

pub(crate) fn infer_media_mime(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "m4s" => "video/iso.segment",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "3gp" => "video/3gpp",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "m3u8" => "application/vnd.apple.mpegurl",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_file_backend_binds_one_file_and_detects_size_changes() {
        let path = std::env::temp_dir().join(format!("soia-cast-{}.mkv", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"initial-media-bytes").unwrap();
        let backend = LocalFileMediaSourceBackend::new(&path).unwrap();

        assert_eq!(backend.label(), "local-file");
        assert_eq!(infer_media_mime(&path), "video/x-matroska");
        assert!(!backend.origin().contains(path.to_string_lossy().as_ref()));
        assert!(backend.validate_file_state().is_ok());

        std::fs::write(&path, b"replacement-media-with-a-different-size").unwrap();
        assert!(backend.validate_file_state().is_err());
        std::fs::remove_file(path).unwrap();
    }
}
