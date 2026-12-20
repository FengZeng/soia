//! Small DASH audio tracks can take minutes to consume at the receiver's pace.
//! Drain the same validated response in the background and serve FFmpeg seeks
//! from the retained prefix. Video and unbounded inputs stay demand-driven.
use super::{seek_position, FfmpegByteStream, AVSEEK_SIZE};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit};

const MAX_AUDIO_BYTES: u64 = 16 * 1024 * 1024;
// A receiver can start a replacement GET before closing the previous one.
static CACHE_SLOTS: Semaphore = Semaphore::const_new(2);

pub(crate) struct RemuxReader {
    source: Source,
    try_audio: bool,
}

enum Source {
    Direct(Box<FfmpegByteStream>),
    Cached(AudioReader),
}

impl RemuxReader {
    pub(crate) fn new(source: FfmpegByteStream, audio: bool) -> Self {
        Self { source: Source::Direct(Box::new(source)), try_audio: audio }
    }

    pub(crate) fn read(&mut self, buffer: &mut [u8]) -> Result<usize, ErrorKind> {
        let source = match &mut self.source {
            Source::Cached(reader) => return reader.read(buffer),
            Source::Direct(source) => source,
        };
        let read = source.read(buffer)?;
        if read > 0 && std::mem::take(&mut self.try_audio) && source.position == read as u64 {
            // The first read already established the length. No HEAD, duplicate
            // GET or wait for a complete download on the playback startup path.
            if let Some((reader, start)) = AudioReader::prepare(source, &buffer[..read]) {
                if let Source::Direct(stream) = std::mem::replace(&mut self.source, Source::Cached(reader)) {
                    if let Err(error) = start.send(stream) {
                        self.source = Source::Direct(error.0);
                    }
                }
            }
        }
        Ok(read)
    }

    pub(crate) fn seek(&mut self, offset: i64, whence: i32) -> Result<i64, String> {
        match &mut self.source {
            Source::Direct(source) => source.seek(offset, whence),
            Source::Cached(reader) => reader.seek(offset, whence),
        }
    }

    pub(crate) fn read_failure(&self) -> Option<&str> {
        match &self.source {
            Source::Direct(source) => source.read_failure(),
            Source::Cached(reader) => reader.failure.as_deref(),
        }
    }
}

struct AudioReader {
    shared: Arc<Mutex<Prefix>>,
    // Updates coalesce. A closed channel also wakes readers on worker failure.
    updates: mpsc::Receiver<()>,
    size: u64,
    position: u64,
    cancelled: Arc<AtomicBool>,
    failure: Option<String>,
}

struct Prefix {
    bytes: Vec<u8>,
    failure: Option<(ErrorKind, String)>,
    _slot: SemaphorePermit<'static>,
}

impl AudioReader {
    fn prepare(
        source: &FfmpegByteStream,
        first: &[u8],
    ) -> Option<(Self, mpsc::Sender<Box<FfmpegByteStream>>)> {
        let size = source.known_size()?;
        if size <= first.len() as u64 || size > MAX_AUDIO_BYTES {
            return None;
        }
        let slot = CACHE_SLOTS.try_acquire().ok()?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size as usize).ok()?;
        bytes.extend_from_slice(first);
        let shared = Arc::new(Mutex::new(Prefix { bytes, failure: None, _slot: slot }));
        let (notify, updates) = mpsc::sync_channel(1);
        let (start, input) = mpsc::channel::<Box<FfmpegByteStream>>();
        let prefix = shared.clone();
        // Only transfer ownership once spawning succeeds. A resource shortage
        // then falls back to reading the original response on the mux worker.
        std::thread::Builder::new().name("soia-cast-audio".into()).spawn(move || {
            let Ok(mut source) = input.recv() else { return; };
            log::debug!("audio prefetch started {} size={size}", source.trace);
            let mut buf = vec![0; 64 * 1024];
            while source.position < size && Arc::strong_count(&prefix) > 1 {
                let count = (size - source.position).min(buf.len() as u64) as usize;
                let result = source.read(&mut buf[..count]);
                let mut data = prefix.lock().unwrap_or_else(|p| p.into_inner());
                match result {
                    Ok(n) if n > 0 => data.bytes.extend_from_slice(&buf[..n]),
                    Ok(_) => {
                        data.failure = Some((ErrorKind::UnexpectedEof, "Incomplete audio response".into()));
                        return;
                    }
                    Err(kind) => {
                        data.failure = source.read_failure().map(|reason| (kind, reason.to_owned()));
                        return;
                    }
                }
                drop(data);
                if matches!(notify.try_send(()), Err(mpsc::TrySendError::Disconnected(_))) {
                    return;
                }
            }
            if source.position == size {
                log::debug!("audio prefetch complete {} size={size}", source.trace);
            }
        }).ok()?;
        Some((Self {
            shared, updates, size, position: first.len() as u64,
            cancelled: source.cancelled.clone(), failure: None,
        }, start))
    }

    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, ErrorKind> {
        let mut closed = false;
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(ErrorKind::Interrupted);
            }
            if self.failure.is_some() {
                return Err(ErrorKind::Other);
            }
            if buffer.is_empty() {
                return Ok(0);
            }
            let data = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            if self.position < data.bytes.len() as u64 {
                let bytes = &data.bytes[self.position as usize..];
                let count = bytes.len().min(buffer.len());
                buffer[..count].copy_from_slice(&bytes[..count]);
                self.position += count as u64;
                return Ok(count);
            }
            if let Some((kind, message)) = &data.failure {
                self.failure = Some(message.clone());
                return Err(*kind);
            }
            if self.position >= self.size {
                return Ok(0);
            }
            if closed {
                self.failure = Some("Audio prefetch stopped before the track was complete".into());
                return Err(ErrorKind::UnexpectedEof);
            }
            drop(data);
            closed = matches!(self.updates.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Disconnected));
        }
    }

    fn seek(&mut self, offset: i64, whence: i32) -> Result<i64, String> {
        if whence == AVSEEK_SIZE {
            return Ok(self.size as i64);
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err("FFmpeg input was cancelled".into());
        }
        self.position = seek_position(offset, whence, self.position, || Ok(self.size))?;
        Ok(self.position.min(i64::MAX as u64) as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::test_stream;
    use crate::media_gateway::tests::read_origin_request;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use url::Url;

    #[tokio::test]
    async fn audio_drains_one_response_ahead_of_playback_and_seeks_in_memory() {
        const SIZE: usize = 8_530_229;
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/audio", origin.local_addr().unwrap())).unwrap();
        let (ready, first_read) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            assert!(read_origin_request(&mut socket).await.contains("range: bytes=0-"));
            let headers = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{SIZE}\r\nContent-Length: {SIZE}\r\nETag: \"audio\"\r\nConnection: close\r\n\r\nA", SIZE - 1);
            socket.write_all(headers.as_bytes()).await.unwrap();
            // Startup must not wait for the rest of the track.
            first_read.await.unwrap();
            let mut bytes = vec![0u8; SIZE - 1];
            bytes[6_275_072 - 1] = 1;
            bytes[6_668_288 - 1] = 2;
            bytes[SIZE - 2] = 3;
            socket.write_all(&bytes).await.unwrap();
        });
        tokio::task::spawn_blocking(move || {
            let mut reader = RemuxReader::new(test_stream(url), true);
            let mut byte = [0];
            assert_eq!(reader.read(&mut byte), Ok(1));
            assert_eq!(byte[0], b'A');
            ready.send(()).unwrap();
            let Source::Cached(cache) = &reader.source else { panic!("expected read ahead"); };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while cache.shared.lock().unwrap().bytes.len() < SIZE {
                assert!(std::time::Instant::now() < deadline, "prefetch did not complete");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(reader.seek(0, 0x10000), Ok(SIZE as i64));
            for (offset, expected) in [(6_668_288, 2), (6_275_072, 1), (0, b'A')] {
                assert_eq!(reader.seek(offset, 0), Ok(offset));
                assert_eq!(reader.read(&mut byte), Ok(1));
                assert_eq!(byte[0], expected);
            }
            assert!(reader.seek(-2, 1).is_err());
            assert_eq!(reader.seek(-1, 2), Ok(SIZE as i64 - 1));
            assert_eq!(reader.read(&mut byte), Ok(1));
            assert_eq!(byte[0], 3);
            assert_eq!(reader.read(&mut byte), Ok(0));
            assert_eq!(reader.read_failure(), None);
        }).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn prefetch_propagates_read_failure_and_cancellation_instead_of_eof() {
        for (cancel, seek_to_end) in [(false, false), (false, true), (true, false)] {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}/audio", origin.local_addr().unwrap())).unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = origin.accept().await.unwrap();
                read_origin_request(&mut socket).await;
                socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/10\r\nContent-Length: 1\r\nConnection: close\r\n\r\na").await.unwrap();
                if !cancel {
                    let (mut next, _) = origin.accept().await.unwrap();
                    read_origin_request(&mut next).await;
                    next.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                }
            });
            tokio::task::spawn_blocking(move || {
                let source = test_stream(url);
                let cancelled = source.cancelled.clone();
                let mut reader = RemuxReader::new(source, true);
                let mut byte = [0];
                assert_eq!(reader.read(&mut byte), Ok(1));
                let Source::Cached(cache) = &reader.source else { panic!("expected read ahead"); };
                if cancel {
                    cancelled.store(true, Ordering::Release);
                    assert_eq!(reader.read(&mut byte), Err(ErrorKind::Interrupted));
                    assert!(reader.read_failure().is_none());
                } else {
                    if seek_to_end {
                        // MOV may probe the end of the file after a failed read.
                        // A known failure must take precedence over the EOF position.
                        assert!(matches!(cache.updates.recv_timeout(Duration::from_secs(3)),
                            Err(mpsc::RecvTimeoutError::Disconnected)));
                        assert_eq!(reader.seek(0, 2), Ok(10));
                    }
                    assert_eq!(reader.read(&mut byte), Err(ErrorKind::PermissionDenied));
                    assert!(reader.read_failure().unwrap().contains("Http(403)"));
                }
            }).await.unwrap();
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn video_large_and_unknown_audio_do_not_prefetch() {
        for (audio, length) in [(false, Some(100)), (true, None), (true, Some(MAX_AUDIO_BYTES + 1))] {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}/media", origin.local_addr().unwrap())).unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = origin.accept().await.unwrap();
                read_origin_request(&mut socket).await;
                let size = length.map(|n| format!("Content-Length: {n}\r\n")).unwrap_or_default();
                socket.write_all(format!("HTTP/1.1 200 OK\r\n{size}Connection: close\r\n\r\na").as_bytes()).await.unwrap();
            });
            tokio::task::spawn_blocking(move || {
                let mut reader = RemuxReader::new(test_stream(url), audio);
                assert_eq!(reader.read(&mut [0]), Ok(1));
                assert!(matches!(reader.source, Source::Direct(_)));
            }).await.unwrap();
            server.await.unwrap();
        }
    }
}
