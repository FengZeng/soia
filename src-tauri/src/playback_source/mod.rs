pub(crate) mod adjacency;
pub(crate) mod bilibili;
pub(crate) mod direct_smb;
pub(crate) mod load;
mod display;
mod key;
pub(crate) mod resolve;

pub(crate) use key::{
    create_dlna_playback_key, create_smb_playback_key, create_webdav_playback_key,
    parse_playback_source, path_extension, path_file_name, path_parent, path_stem,
    resolve_local_media_path, PlaybackSource,
};

/// mpv's built-in extractor is disabled. These pages cannot fall back to
/// native playback when yt-dlp fails, even if the HTTP response is successful.
pub(crate) fn requires_extraction(source: &str) -> bool {
    crate::ytdlp::YoutubePage::parse(source).is_some() || bilibili::is_page(source)
}
