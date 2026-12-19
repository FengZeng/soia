//! One lazy SMB file per reader. The owner chooses whether to share a reader.
//! Reads use explicit offsets and do not depend on a listener or playback state.
use super::http::redact_url;
use crate::network::protocols::smb::{open_playback_url, SmbPlaybackFile, SmbReadRangeResult};
use log::{debug, warn};
use std::sync::{Arc, Mutex};
use url::Url;

const SMB_STREAM_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

pub(super) fn smb_media_origin(open_url: &str) -> Option<String> {
    let mut url = Url::parse(open_url).ok()?;
    if url.scheme() != "smb" {
        return None;
    }
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    Some(url.to_string())
}

pub(super) struct SmbReader {
    origin: String,
    open_url: String,
    file: Arc<Mutex<Option<SmbPlaybackFile>>>,
}

impl SmbReader {
    pub(super) fn new(origin: String, open_url: String) -> Self {
        Self {
            origin,
            open_url,
            file: Arc::new(Mutex::new(None)),
        }
    }

    pub(super) fn origin(&self) -> &str {
        &self.origin
    }

    pub(super) fn matches(&self, origin: &str, open_url: &str) -> bool {
        self.origin == origin && self.open_url == open_url
    }

    pub(super) async fn chunk_size(&self) -> Result<u64, String> {
        self.ensure_open().await?;
        Ok(Self::smb_chunk_size(&self.file))
    }

    async fn ensure_open(&self) -> Result<(), String> {
        {
            let guard = self.file.lock().map_err(|error| error.to_string())?;
            if guard.is_some() {
                return Ok(());
            }
        }
        let opened = open_playback_url(self.open_url.clone()).await?;
        let mut guard = self.file.lock().map_err(|error| error.to_string())?;
        if guard.is_none() {
            *guard = Some(opened);
        }
        Ok(())
    }

    fn clear_playback_file(&self) {
        if let Ok(mut guard) = self.file.lock() {
            *guard = None;
        }
    }

    pub(super) async fn file_size(&self) -> Result<Option<u64>, String> {
        self.ensure_open().await?;
        let guard = self.file.lock().map_err(|error| error.to_string())?;
        Ok(guard.as_ref().and_then(|f| f.file_size()))
    }

    fn smb_chunk_size(file: &Arc<Mutex<Option<SmbPlaybackFile>>>) -> u64 {
        let negotiated = file
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref()?.max_read_size())
            .map(u64::from)
            .unwrap_or(SMB_STREAM_CHUNK_BYTES);
        let chunk_size = negotiated.min(SMB_STREAM_CHUNK_BYTES).max(64 * 1024);
        debug!("media gateway: SMB chunk size negotiated={negotiated} effective={chunk_size}");
        chunk_size
    }

    pub(super) async fn read_range(
        &self,
        offset: u64,
        length: usize,
    ) -> Result<SmbReadRangeResult, String> {
        match self.read_range_once(offset, length).await {
            Ok(result) => Ok(result),
            Err(first_error) => {
                warn!(
                    "media gateway: SMB persistent read failed, reconnecting url={} offset={} length={} error={first_error}",
                    redact_url(&self.origin),
                    offset,
                    length
                );
                self.clear_playback_file();
                self.read_range_once(offset, length).await
            }
        }
    }

    async fn read_range_once(
        &self,
        offset: u64,
        length: usize,
    ) -> Result<SmbReadRangeResult, String> {
        self.ensure_open().await?;
        let file = self.file.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let mut guard = file.lock().map_err(|error| error.to_string())?;
            let f = guard
                .as_mut()
                .ok_or_else(|| "SMB file is not open".to_string())?;
            f.read_range(offset, length)
        })
        .await
        .map_err(|error| format!("SMB read task failed: {error}"))?
    }

    pub(super) async fn read_pipeline(
        &self,
        requests: &[(u64, u32)],
    ) -> Result<SmbReadRangeResult, String> {
        match self.read_pipeline_once(requests).await {
            Ok(result) => Ok(result),
            Err(first_error) => {
                warn!(
                    "media gateway: SMB pipeline read failed, reconnecting url={} error={first_error}",
                    redact_url(&self.origin),
                );
                self.clear_playback_file();
                self.read_pipeline_once(requests).await
            }
        }
    }

    async fn read_pipeline_once(
        &self,
        requests: &[(u64, u32)],
    ) -> Result<SmbReadRangeResult, String> {
        self.ensure_open().await?;
        let file = self.file.clone();
        let requests = requests.to_vec();
        tauri::async_runtime::spawn_blocking(move || {
            let mut guard = file.lock().map_err(|error| error.to_string())?;
            let f = guard
                .as_mut()
                .ok_or_else(|| "SMB file is not open".to_string())?;
            f.read_pipeline(&requests)
        })
        .await
        .map_err(|error| format!("SMB pipeline task failed: {error}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_smb_readers_own_separate_lazy_file_handles() {
        let open_url = "smb://fixture:secret@nas.test/share/file.mkv";
        let origin = smb_media_origin(open_url).unwrap();
        let first = SmbReader::new(origin.clone(), open_url.to_owned());
        let second = SmbReader::new(origin, open_url.to_owned());

        assert!(!Arc::ptr_eq(&first.file, &second.file));
        assert!(first.file.lock().unwrap().is_none());
        assert!(second.file.lock().unwrap().is_none());
        assert_eq!(first.origin(), "smb://nas.test/share/file.mkv");
    }
}
