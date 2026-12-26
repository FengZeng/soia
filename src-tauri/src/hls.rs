use serde::Serialize;
use std::io::Read;
use std::path::Path;
use url::Url;

/// Used both for the initial playlist and for the renditions actually opened by mpv.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParsedPlaylistMetadata {
    pub has_end_list: bool,
    pub playlist_type: Option<String>,
    pub target_duration: Option<f64>,
    pub has_hls_tags: bool,
    pub is_master: bool,
}

impl ParsedPlaylistMetadata {
    pub(crate) fn observe_tag(&mut self, line: &str) {
        let Some(tag) = line.strip_prefix("#EXT-X-") else { return };
        self.has_hls_tags = true;
        let (name, value) = tag.split_once(':').unwrap_or((tag, ""));
        if name.eq_ignore_ascii_case("STREAM-INF") || name.eq_ignore_ascii_case("I-FRAME-STREAM-INF") {
            self.is_master = true;
        } else if tag.eq_ignore_ascii_case("ENDLIST") {
            self.has_end_list = true;
        } else if name.eq_ignore_ascii_case("PLAYLIST-TYPE") {
            self.playlist_type = (!value.trim().is_empty()).then(|| value.trim().to_ascii_uppercase());
        } else if name.eq_ignore_ascii_case("TARGETDURATION") {
            self.target_duration = value.trim().parse().ok();
        }
    }

    pub(crate) fn live_status(&self) -> Option<bool> {
        // ENDLIST and PLAYLIST-TYPE belong to the media playlist, never its master.
        if !self.has_hls_tags || self.is_master {
            return None;
        }
        Some(!self.has_end_list && self.playlist_type.as_deref() != Some("VOD"))
    }
}

/// Local HLS bypasses the HTTP gateway. Only report VOD if every reachable
/// rendition is a recording. Bound both file reads and cycles in a master.
pub(crate) fn local_live_status(path: &Path) -> Option<bool> {
    let mut remaining_bytes = 8 * 1024 * 1024u64;
    let mut remaining_files = 32usize;
    let mut pending = vec![Url::from_file_path(std::path::absolute(path).ok()?).ok()?];
    while let Some(playlist) = pending.pop() {
        if playlist.scheme() != "file" || playlist.host_str().is_some() {
            return None;
        }
        let path = playlist.to_file_path().ok()?;
        if !path.is_file() {
            return None;
        }
        remaining_files = remaining_files.checked_sub(1)?;
        let mut content = String::new();
        let file = std::fs::File::open(path).ok()?;
        file.take(remaining_bytes + 1).read_to_string(&mut content).ok()?;
        remaining_bytes = remaining_bytes.checked_sub(content.len() as u64)?;
        let mut lines = content.trim_start_matches('\u{feff}').lines().map(str::trim);
        if lines.next()? != "#EXTM3U" {
            return None;
        }
        let mut metadata = ParsedPlaylistMetadata::default();
        for line in lines.clone() {
            metadata.observe_tag(line);
        }
        if !metadata.is_master {
            if metadata.live_status()? {
                return Some(true);
            }
            continue;
        }

        let mut expect_variant = false;
        let mut found_variant = false;
        for line in lines.filter(|line| !line.is_empty()) {
            let uri = if line.starts_with("#EXT-X-STREAM-INF:") {
                if expect_variant {
                    return None;
                }
                expect_variant = true;
                continue;
            } else if line.starts_with("#EXT-X-MEDIA:") || line.starts_with("#EXT-X-I-FRAME-STREAM-INF:") {
                // In-band renditions have no URI of their own.
                let Some((_, value)) = line.split_once("URI=\"") else { continue };
                value.split_once('"')?.0
            } else if !line.starts_with('#') && expect_variant {
                expect_variant = false;
                found_variant = true;
                line
            } else {
                continue;
            };
            if pending.len() >= remaining_files {
                return None;
            }
            pending.push(playlist.join(uri).ok()?);
        }
        if !found_variant || expect_variant {
            return None;
        }
    }
    Some(false)
}
