use super::is_loopback_media_url;
use super::range::{parse_content_range, validate_range_response, ByteRange};
use crate::mpv::DiscImageProbe;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE};
use reqwest::{Client, StatusCode};
use std::cell::Cell;
use std::collections::VecDeque;
use std::io;
use tokio::sync::oneshot;

const PROBE_BLOCK_SIZE: u64 = 64 * 1024;
const PROBE_CACHE_BLOCKS: usize = 16;

pub(crate) async fn probe_network_disc_image(url: &str) -> Result<Option<&'static str>, String> {
    if !is_loopback_media_url(url) {
        return Err("Network disc images require a Soia media gateway URL.".into());
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(super::UPSTREAM_READ_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let mut reader = DiscImageReader::new(client, url.to_owned());
    let runtime = tokio::runtime::Handle::current();
    let (cancel, mut cancelled) = oneshot::channel::<()>();

    let probe = tokio::task::spawn_blocking(move || {
        let mut failure = None::<String>;
        let image_size = Cell::new(None);
        let probe = crate::mpv::probe_remote_disc_image(&image_size, |offset, buffer| {
            if let Some(error) = &failure {
                return Err(io::Error::other(error.clone()));
            }
            let result = runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = &mut cancelled => Err("Disc image probe was cancelled.".to_owned()),
                    result = reader.read_at(offset, buffer) => result,
                }
            });
            // Only a successful, validated read can supply a size for the fallback.
            image_size.set(if result.is_ok() { reader.size } else { None });
            result.map_err(|error| {
                failure = Some(error.clone());
                io::Error::other(error)
            })
        });
        match (probe, failure) {
            (Some(probe), _) => {
                let protocol = probe.protocol();
                let method = match probe {
                    DiscImageProbe::Standard(_) => "standard probe",
                    DiscImageProbe::BackupUdfAnchor => "backup UDF anchor fallback",
                };
                log::info!("Network ISO auto-detection identified {protocol} via {method}");
                Ok(Some(protocol))
            }
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    });
    let result = tokio::time::timeout(super::UPSTREAM_READ_TIMEOUT, probe).await;
    // Dropping the preparation future also drops the sender and cancels a pending block read.
    drop(cancel);
    result.map_err(|_| "Timed out while reading the network disc image.".to_owned())?
        .map_err(|error| format!("Disc image probe failed: {error}"))?
}

struct DiscImageReader {
    client: Client,
    url: String,
    size: Option<u64>,
    blocks: VecDeque<(u64, Vec<u8>)>,
}

impl DiscImageReader {
    fn new(client: Client, url: String) -> Self {
        Self { client, url, size: None, blocks: VecDeque::new() }
    }

    async fn read_at(&mut self, mut offset: u64, mut buffer: &mut [u8]) -> Result<usize, String> {
        let mut copied = 0;
        while !buffer.is_empty() && self.size.is_none_or(|size| offset < size) {
            let start = offset / PROBE_BLOCK_SIZE * PROBE_BLOCK_SIZE;
            let block = self.block(start).await?;
            let within_block = (offset - start) as usize;
            let Some(source) = block.get(within_block..) else { break };
            let count = source.len().min(buffer.len());
            if count == 0 {
                break;
            }
            buffer[..count].copy_from_slice(&source[..count]);
            buffer = &mut buffer[count..];
            copied += count;
            offset += count as u64;
        }
        Ok(copied)
    }

    async fn block(&mut self, start: u64) -> Result<&[u8], String> {
        let block = if let Some(index) = self.blocks.iter().position(|(offset, _)| *offset == start) {
            self.blocks.remove(index).expect("located cached disc block")
        } else {
            let data = self.fetch_block(start).await?;
            if self.blocks.len() == PROBE_CACHE_BLOCKS {
                self.blocks.pop_front();
            }
            (start, data)
        };
        self.blocks.push_back(block);
        Ok(&self.blocks.back().expect("inserted disc block").1)
    }

    async fn fetch_block(&mut self, start: u64) -> Result<Vec<u8>, String> {
        let end = start.saturating_add(PROBE_BLOCK_SIZE - 1);
        let mut response = self.client.get(&self.url)
            .header(RANGE, format!("bytes={start}-{end}"))
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|error| format!("Disc image range request failed: {}", error.without_url()))?;
        if start == 0 && response.status() == StatusCode::RANGE_NOT_SATISFIABLE
            && response.headers().get(CONTENT_RANGE).is_some_and(|value| value == "bytes */0")
        {
            self.size = Some(0);
            return Ok(Vec::new());
        }
        if !response.status().is_success() {
            return Err(format!("Network ISO range request failed with HTTP {}.", response.status()));
        }
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(format!("Network ISO playback requires byte-range access (HTTP 206, received {}).", response.status()));
        }
        let (_, _, size) = response.headers().get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range)
            .ok_or_else(|| "Disc image server returned an invalid Content-Range.".to_owned())?;
        if self.size.is_some_and(|previous| previous != size) {
            return Err("Disc image size changed during playback preparation.".into());
        }
        let range = ByteRange { start, end: end.min(size - 1) };
        validate_range_response(response.status(), response.headers(), range, size)?;

        let expected = range.len() as usize;
        let mut bytes = Vec::with_capacity(expected);
        while let Some(chunk) = response.chunk().await.map_err(|error| error.without_url().to_string())? {
            if chunk.len() > expected - bytes.len() {
                return Err("Disc image range returned more bytes than requested.".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != expected {
            return Err("Disc image range ended before all requested bytes arrived.".into());
        }
        self.size = Some(size);
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{DiscImageReader, PROBE_BLOCK_SIZE};
    use crate::media_gateway::wire::{parse_request, read_request_header, write_response, RequestHeaderRead};
    use reqwest::Client;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    async fn read_range(stream: &mut TcpStream) -> String {
        let RequestHeaderRead::Complete(bytes) = read_request_header(stream).await.unwrap() else {
            panic!("expected range request");
        };
        let (method, _, range) = parse_request(&String::from_utf8(bytes).unwrap()).unwrap();
        assert_eq!(method, "GET");
        range.unwrap()
    }

    fn client() -> Client {
        Client::builder().no_proxy().timeout(Duration::from_secs(2)).build().unwrap()
    }

    #[tokio::test]
    async fn reads_bounded_ranges_and_reuses_cached_disc_blocks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/stream/test", listener.local_addr().unwrap());
        let size = PROBE_BLOCK_SIZE + 512;
        let server = tokio::spawn(async move {
            for (start, end, byte) in [(0, PROBE_BLOCK_SIZE - 1, 1), (PROBE_BLOCK_SIZE, size - 1, 2)] {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert_eq!(read_range(&mut stream).await, format!("bytes={start}-{}", start + PROBE_BLOCK_SIZE - 1));
                let range = format!("bytes {start}-{end}/{size}");
                let len = end - start + 1;
                write_response(&mut stream, 206, "Partial Content", "application/octet-stream", Some(len), Some(&range), Some("bytes")).await.unwrap();
                stream.write_all(&vec![byte; len as usize]).await.unwrap();
            }
        });
        let mut reader = DiscImageReader::new(client(), url);
        let mut buffer = [0; 1024];
        assert_eq!(reader.read_at(PROBE_BLOCK_SIZE - 512, &mut buffer).await.unwrap(), 1024);
        assert_eq!(buffer[..512], [1; 512]);
        assert_eq!(buffer[512..], [2; 512]);
        server.await.unwrap();
        assert_eq!(reader.read_at(0, &mut buffer).await.unwrap(), 1024);
        assert_eq!(buffer, [1; 1024]);
        assert_eq!(reader.read_at(size - 256, &mut buffer).await.unwrap(), 256);
        assert_eq!(reader.read_at(size, &mut buffer).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn rejects_servers_that_ignore_range_without_waiting_for_the_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/stream/test", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_range(&mut stream).await;
            write_response(&mut stream, 200, "OK", "application/octet-stream", Some(40_000_000_000), None, None).await.unwrap();
            // Leave the body pending until the caller rejects the headers.
            std::future::pending::<()>().await;
        });
        let mut reader = DiscImageReader::new(client(), url);
        let error = reader.read_at(0, &mut [0; 2048]).await.unwrap_err();
        server.abort();
        assert!(error.contains("HTTP 206"), "{error}");
    }
}
