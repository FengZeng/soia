use url::Url;

/// Known webpage routes where mpv would receive HTML without extraction.
/// Leave unknown paths and media endpoints eligible for native playback.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum YoutubePage {
    Video(String),
    Playlist,
}

impl YoutubePage {
    pub(crate) fn parse(source: &str) -> Option<Self> {
        let url = Url::parse(source.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty() || url.password().is_some() || url.port().is_some()
        {
            return None;
        }

        let path = url.path().trim_end_matches('/');
        let id = match url.host_str()? {
            "youtu.be" | "www.youtu.be" => path.strip_prefix('/')?.to_string(),
            "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
                if path == "/playlist" || path.strip_prefix("/show/").is_some_and(is_id) {
                    return Some(Self::Playlist);
                }
                if path == "/watch" {
                    url.query_pairs().find(|(key, _)| key == "v")?.1.into_owned()
                } else {
                    let (kind, id) = path.strip_prefix('/')?.split_once('/')?;
                    if !matches!(kind, "shorts" | "live" | "embed" | "v") {
                        return None;
                    }
                    id.to_string()
                }
            }
            "youtube-nocookie.com" | "www.youtube-nocookie.com" => {
                path.strip_prefix("/embed/")?.to_string()
            }
            _ => return None,
        };
        is_id(&id).then_some(Self::Video(id))
    }
}

fn is_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::YoutubePage;

    #[test]
    fn distinguishes_playlist_pages_from_videos_in_a_playlist() {
        for source in [
            "https://www.youtube.com/playlist?list=PL1",
            "https://music.youtube.com/show/example",
            "https://m.youtube.com/playlist/?list=PL1",
        ] {
            assert_eq!(YoutubePage::parse(source), Some(YoutubePage::Playlist), "{source}");
        }
        for source in [
            "https://youtu.be/X0-3a2B_yZ1?t=2",
            "https://www.youtube.com/watch?list=PL1&v=X0-3a2B_yZ1",
            "https://m.youtube.com/shorts/X0-3a2B_yZ1/",
            "http://music.youtube.com/watch?v=X0-3a2B_yZ1",
            "https://youtube.com/live/X0-3a2B_yZ1",
            "https://www.youtube-nocookie.com/embed/X0-3a2B_yZ1",
        ] {
            assert_eq!(YoutubePage::parse(source), Some(YoutubePage::Video("X0-3a2B_yZ1".into())), "{source}");
        }
    }
}
