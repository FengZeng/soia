use super::FfmpegRangeRequest;
use crate::media_gateway::metrics::DownloadSpeedRecorder;
use crate::media_gateway::range::{
    validate_range_response, ByteRange, PARALLEL_RANGE_CHUNK_BYTES, PARALLEL_RANGE_CONNECTIONS,
};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(super) struct ParallelRangeReader {
    request: FfmpegRangeRequest,
    size: u64,
    chunks: BTreeMap<u64, ParallelRangeChunk>,
    pending: HashSet<u64>,
    slots: Arc<Semaphore>,
    cancelled: Arc<AtomicBool>,
    receiver: mpsc::Receiver<ParallelRangeResult>,
    sender: mpsc::Sender<ParallelRangeResult>,
    download_speed_recorder: DownloadSpeedRecorder,
}

struct ParallelRangeResult {
    start: u64,
    data: Result<ParallelRangeChunk, String>,
}

struct ParallelRangeChunk {
    bytes: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

impl ParallelRangeReader {
    pub(super) fn new(
        request: FfmpegRangeRequest,
        size: u64,
        slots: Arc<Semaphore>,
        download_speed_recorder: DownloadSpeedRecorder,
    ) -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            request,
            size,
            chunks: BTreeMap::new(),
            pending: HashSet::new(),
            slots,
            cancelled: Arc::new(AtomicBool::new(false)),
            receiver,
            sender,
            download_speed_recorder,
        }
    }

    pub(super) fn read_at(&mut self, position: u64, buffer: &mut [u8]) -> Result<usize, String> {
        if position >= self.size {
            return Ok(0);
        }
        let chunk_start = position / PARALLEL_RANGE_CHUNK_BYTES * PARALLEL_RANGE_CHUNK_BYTES;
        self.schedule_window(chunk_start)?;
        loop {
            if let Some(chunk) = self.chunks.get(&chunk_start) {
                let chunk_offset = position.saturating_sub(chunk_start) as usize;
                if chunk_offset >= chunk.bytes.len() {
                    return Err("parallel range chunk ended before the requested offset".to_string());
                }
                let read = buffer.len().min(chunk.bytes.len() - chunk_offset);
                buffer[..read].copy_from_slice(&chunk.bytes[chunk_offset..chunk_offset + read]);
                if chunk_offset + read == chunk.bytes.len() {
                    self.chunks.remove(&chunk_start);
                }
                return Ok(read);
            }
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => {
                    self.pending.remove(&result.start);
                    self.chunks.insert(result.start, result.data?);
                    self.schedule_window(chunk_start)?;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if self.request.cancelled.load(Ordering::Acquire) => {
                    return Err("FFmpeg input was cancelled".to_string());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.schedule_window(chunk_start)?,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("parallel range workers stopped unexpectedly".to_string());
                }
            }
        }
    }

    fn schedule_window(&mut self, window_start: u64) -> Result<(), String> {
        for index in 0..PARALLEL_RANGE_CONNECTIONS {
            let start = window_start.saturating_add(index as u64 * PARALLEL_RANGE_CHUNK_BYTES);
            if start >= self.size || self.chunks.contains_key(&start) || self.pending.contains(&start) {
                continue;
            }
            // A seek drops the reader, but its blocking workers can still be returning from I/O.
            let Ok(permit) = self.slots.clone().try_acquire_owned() else {
                break;
            };
            let range = ByteRange::chunk(start, self.size - 1);
            let total_size = self.size;
            let request = self.request.clone();
            let sender = self.sender.clone();
            let cancelled = self.cancelled.clone();
            let recorder = self.download_speed_recorder.clone();
            std::thread::Builder::new()
                .spawn(move || {
                    let data = fetch_blocking_parallel_range(
                        &request, range, total_size, &cancelled, &recorder,
                    )
                    .map(|bytes| ParallelRangeChunk { bytes, _permit: permit });
                    let _ = sender.send(ParallelRangeResult { start, data });
                })
                .map_err(|error| format!("failed to start an FFmpeg range worker: {error}"))?;
            self.pending.insert(start);
        }
        Ok(())
    }
}

impl Drop for ParallelRangeReader {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn fetch_blocking_parallel_range(
    request: &FfmpegRangeRequest,
    range: ByteRange,
    total_size: u64,
    reader_cancelled: &AtomicBool,
    recorder: &DownloadSpeedRecorder,
) -> Result<Vec<u8>, String> {
    let check_cancelled = || {
        if reader_cancelled.load(Ordering::Acquire) || request.cancelled.load(Ordering::Acquire) {
            return Err("FFmpeg input was cancelled".to_string());
        }
        Ok(())
    };
    check_cancelled()?;
    let mut response = request.fetch(range.start, Some(range.end), Some(reader_cancelled))
        .map_err(|error| format!("{error:?}"))?;
    validate_range_response(response.status(), response.headers(), range, total_size)?;

    let expected_size = range.len() as usize;
    let mut bytes = vec![0; expected_size + 1];
    let mut received = 0;
    while received < bytes.len() {
        check_cancelled()?;
        let started_at = Instant::now();
        let read = response
            .read(&mut bytes[received..])
            .map_err(|error| format!("parallel range body read failed: {error}"))?;
        if read == 0 {
            break;
        }
        recorder.record_transfer(read, started_at, Instant::now());
        received += read;
    }
    if received != expected_size {
        return Err(format!(
            "upstream range body length differs from Content-Range: expected {expected_size} bytes, received {received}",
        ));
    }
    bytes.truncate(expected_size);
    Ok(bytes)
}
