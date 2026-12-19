use super::MediaSourceBackend;
use crate::media_gateway::http::redact_url;
use crate::media_gateway::metrics::DownloadSpeedRecorder;
use crate::media_gateway::range::{parse_open_ended_range, parse_single_byte_range};
use crate::media_gateway::smb::SmbReader;
use crate::media_gateway::wire::{write_response, write_status};
use crate::media_gateway::{new_download_speed_meter, DownloadSpeedMeterHandle};
use futures_util::future::BoxFuture;
use log::{debug, warn};
use reqwest::StatusCode;
use std::time::Instant;
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const SMB_PIPELINE_DEPTH: usize = 4;

pub(in crate::media_gateway) struct SmbMediaSourceBackend {
    reader: SmbReader,
    allow_loopback_reuse: bool,
    download_speed_meter: DownloadSpeedMeterHandle,
}

impl SmbMediaSourceBackend {
    pub(in crate::media_gateway) fn new(
        origin: String,
        open_url: String,
        allow_loopback_reuse: bool,
    ) -> Self {
        Self {
            reader: SmbReader::new(origin, open_url),
            allow_loopback_reuse,
            download_speed_meter: new_download_speed_meter(),
        }
    }
}

impl MediaSourceBackend for SmbMediaSourceBackend {
    fn label(&self) -> &'static str {
        "smb"
    }

    fn origin(&self) -> &str {
        self.reader.origin()
    }

    fn matches_loopback_smb_source(&self, origin: &str, open_url: &str) -> bool {
        self.allow_loopback_reuse && self.reader.matches(origin, open_url)
    }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle {
        &self.download_speed_meter
    }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(handle_smb_stream_source(self, stream, method, range))
    }
}

async fn handle_smb_stream_source(
    backend: &SmbMediaSourceBackend,
    stream: &mut TcpStream,
    method: &str,
    range: Option<&str>,
) -> Result<(), String> {
    let remote_url = backend.origin();
    let download_speed_recorder =
        DownloadSpeedRecorder::new(backend.download_speed_meter.clone());
    debug!("media gateway: fetch {}", redact_url(remote_url));
    let total_size = match backend.reader.file_size().await {
        Ok(Some(size)) => size,
        Ok(None) => {
            write_status(stream, method, 502, "Bad Gateway", b"SMB file size unavailable").await?;
            return Ok(());
        }
        Err(error) => {
            warn!(
                "media gateway: SMB metadata failed url={} error={error}",
                redact_url(remote_url)
            );
            return Err(error);
        }
    };

    let (status, response_start, response_end, content_range) = if let Some(range) = range {
        let parsed_range = parse_open_ended_range(Some(range))
            .and_then(|start| {
                (start < total_size).then(|| {
                    let end = total_size.saturating_sub(1);
                    (start, end)
                })
            })
            .or_else(|| parse_single_byte_range(range, total_size));
        let Some((start, end)) = parsed_range else {
            write_response(
                stream,
                StatusCode::RANGE_NOT_SATISFIABLE.as_u16(),
                StatusCode::RANGE_NOT_SATISFIABLE
                    .canonical_reason()
                    .unwrap_or("Range Not Satisfiable"),
                "text/plain; charset=utf-8",
                Some(0),
                Some(&format!("bytes */{total_size}")),
                Some("bytes"),
            )
            .await?;
            return Ok(());
        };
        (
            StatusCode::PARTIAL_CONTENT,
            start,
            end,
            Some(format!("bytes {start}-{end}/{total_size}")),
        )
    } else {
        let end = total_size.saturating_sub(1);
        (StatusCode::OK, 0, end, None)
    };

    let content_length = if total_size == 0 {
        0
    } else {
        response_end.saturating_sub(response_start).saturating_add(1)
    };
    write_response(
        stream,
        status.as_u16(),
        status.canonical_reason().unwrap_or("OK"),
        "application/octet-stream",
        Some(content_length),
        content_range.as_deref(),
        Some("bytes"),
    )
    .await?;

    if method == "HEAD" || content_length == 0 {
        return Ok(());
    }

    let chunk_size = backend.reader.chunk_size().await?;
    let mut next = response_start;
    while next <= response_end {
        // Build a batch of pipeline requests (up to SMB_PIPELINE_DEPTH chunks)
        let mut requests: Vec<(u64, u32)> = Vec::with_capacity(SMB_PIPELINE_DEPTH);
        let mut batch_next = next;
        for _ in 0..SMB_PIPELINE_DEPTH {
            if batch_next > response_end {
                break;
            }
            let length = response_end
                .saturating_sub(batch_next)
                .saturating_add(1)
                .min(chunk_size) as u32;
            requests.push((batch_next, length));
            batch_next = batch_next.saturating_add(length as u64);
        }

        if requests.len() <= 1 {
            // Single chunk: use the simpler read_range path
            let length = requests.first().map(|r| r.1 as usize).unwrap_or(0);
            let read_started_at = Instant::now();
            let chunk = match backend.reader.read_range(next, length).await {
                Ok(chunk) => chunk,
                Err(error) => {
                    warn!(
                        "media gateway: SMB read failed url={} offset={} length={} error={error}",
                        redact_url(remote_url),
                        next,
                        length
                    );
                    return Err(error);
                }
            };
            if chunk.data.is_empty() {
                break;
            }
            download_speed_recorder.record_transfer(
                chunk.data.len(),
                read_started_at,
                Instant::now(),
            );
            stream
                .write_all(&chunk.data)
                .await
                .map_err(|error| error.to_string())?;
            next = next.saturating_add(chunk.data.len() as u64);
        } else {
            // Multiple chunks: use pipeline read for better throughput
            let read_started_at = Instant::now();
            let batch = match backend.reader.read_pipeline(&requests).await {
                Ok(batch) => batch,
                Err(error) => {
                    warn!(
                        "media gateway: SMB pipeline read failed url={} offset={} count={} error={error}",
                        redact_url(remote_url),
                        next,
                        requests.len()
                    );
                    return Err(error);
                }
            };
            if batch.data.is_empty() {
                break;
            }
            download_speed_recorder.record_transfer(
                batch.data.len(),
                read_started_at,
                Instant::now(),
            );
            stream
                .write_all(&batch.data)
                .await
                .map_err(|error| error.to_string())?;
            next = next.saturating_add(batch.data.len() as u64);
        }
    }

    Ok(())
}
