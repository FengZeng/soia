use std::sync::{Mutex, OnceLock};
use tauri::AppHandle;

const DEFAULT_YTDLP_MAX_HEIGHT: u32 = 1080;

#[derive(Clone)]
pub(crate) struct YtdlpSettings {
    pub(crate) binary: YtdlpBinarySettings,
    pub(crate) cookies: YtdlpCookieSettings,
    pub(crate) format: YtdlpFormatSettings,
}

#[derive(Clone)]
pub(crate) struct YtdlpBinarySettings {
    pub(crate) path: Option<String>,
}

#[derive(Clone)]
pub(crate) struct YtdlpCookieSettings {
    pub(crate) browser: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct YtdlpFormatSettings {
    pub(crate) max_height: u32,
    pub(crate) video_codec: YtdlpVideoCodec,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) enum YtdlpVideoCodec {
    #[default]
    Auto,
    H264,
    H265,
    Av1,
    Vp9,
}

impl YtdlpVideoCodec {
    pub(crate) fn from_setting(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "h.264" | "h264" | "avc" => Self::H264,
            "h.265" | "h265" | "hevc" => Self::H265,
            "av1" => Self::Av1,
            "vp9" => Self::Vp9,
            _ => Self::Auto,
        }
    }

    pub(crate) fn setting_value(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::Av1 => "AV1",
            Self::Vp9 => "VP9",
        }
    }

    fn prefixes(self) -> &'static [&'static str] {
        match self {
            Self::Auto => &[],
            Self::H264 => &["avc1", "avc3", "h264"],
            Self::H265 => &["hev1", "hvc1", "hevc", "h265"],
            Self::Av1 => &["av01", "av1"],
            Self::Vp9 => &["vp9", "vp09"],
        }
    }

    pub(crate) fn matches(self, codec: &str) -> bool {
        let codec = codec.to_ascii_lowercase();
        self.prefixes().iter().any(|prefix| codec.starts_with(prefix))
    }
}

impl YtdlpSettings {
    pub(crate) fn new(
        binary_path: Option<String>,
        cookies_from_browser: Option<String>,
        format: YtdlpFormatSettings,
    ) -> Self {
        Self {
            binary: YtdlpBinarySettings { path: binary_path },
            cookies: YtdlpCookieSettings {
                browser: cookies_from_browser,
            },
            format,
        }
    }

    fn with_resolved_binary(mut self) -> Self {
        self.binary.path = super::executable::resolve(self.binary.path.as_deref());
        self
    }
}

impl Default for YtdlpFormatSettings {
    fn default() -> Self {
        Self {
            max_height: DEFAULT_YTDLP_MAX_HEIGHT,
            video_codec: YtdlpVideoCodec::Auto,
        }
    }
}

impl YtdlpFormatSettings {
    fn preferred_codec_selector(&self, prefer_aac: bool) -> String {
        let prefixes = self.video_codec.prefixes();
        if prefixes.is_empty() {
            return String::new();
        }
        let filter = format!(
            "[height<={}][vcodec~='^({})']",
            self.max_height,
            prefixes.join("|"),
        );
        let mut selectors = Vec::new();
        if prefer_aac {
            selectors.push(format!("bv*{filter}+ba[acodec^=mp4a]"));
            selectors.push(format!("bv*{filter}+ba[ext=m4a]"));
        }
        selectors.push(format!("bv*{filter}+ba"));
        selectors.push(format!("b{filter}"));
        format!("{}/", selectors.join("/"))
    }

    pub(crate) fn selector(&self) -> String {
        let max_height = self.max_height;
        format!(
            "{}bv*[height={max_height}][vcodec^=avc1]+ba/\
             bv*[height={max_height}][vcodec^=h264]+ba/\
             bv*[height={max_height}][vcodec^=vp9.2]+ba/\
             bv*[height={max_height}][vcodec^=vp9]+ba/\
             bv*[height={max_height}][vcodec^=av01]+ba/\
             bv*[height={max_height}][vcodec^=hev1]+ba/\
             bv*[height={max_height}][vcodec^=hvc1]+ba/\
             bv*[height={max_height}]+ba/\
             bv*[height<={max_height}][vcodec^=avc1]+ba/\
             bv*[height<={max_height}][vcodec^=h264]+ba/\
             bv*[height<={max_height}][vcodec^=vp9.2]+ba/\
             bv*[height<={max_height}][vcodec^=vp9]+ba/\
             bv*[height<={max_height}][vcodec^=av01]+ba/\
             bv*[height<={max_height}][vcodec^=hev1]+ba/\
             bv*[height<={max_height}][vcodec^=hvc1]+ba/\
             b[height<={max_height}]/\
             bv*[height<={max_height}]+ba/\
             bv*+ba/b",
            self.preferred_codec_selector(false),
        )
    }

    #[cfg(desktop)]
    pub(crate) fn download_selector(&self, allow_merge: bool) -> String {
        let height = format!("[height<={}]", self.max_height);
        let select = |filters: &str| {
            if allow_merge {
                format!("bv*{filters}+ba/b{filters}")
            } else {
                format!("b{filters}[protocol^=http]")
            }
        };
        let codecs = self.video_codec.prefixes();
        let fallback = select(&height);
        if codecs.is_empty() {
            return fallback;
        }
        let preferred = select(&format!("{height}[vcodec~='^({})']", codecs.join("|")));
        format!("{preferred}/{fallback}")
    }

    /// Cast receivers commonly accept AAC in MPEG-TS/fMP4 more reliably than WebM/Opus.
    /// Normal playback can use Opus directly.
    pub(crate) fn cast_selector(&self) -> String {
        let max_height = self.max_height;
        format!(
            "{}bv*[height={max_height}][vcodec^=avc1]+ba[acodec^=mp4a]/\
             bv*[height={max_height}][vcodec^=avc1]+ba[ext=m4a]/\
             bv*[height={max_height}][vcodec^=avc1]+ba/\
             bv*[height={max_height}][vcodec^=h264]+ba[acodec^=mp4a]/\
             bv*[height={max_height}][vcodec^=h264]+ba[ext=m4a]/\
             bv*[height={max_height}][vcodec^=h264]+ba/\
             bv*[height={max_height}]+ba[acodec^=mp4a]/\
             bv*[height={max_height}]+ba[ext=m4a]/\
             bv*[height={max_height}]+ba/\
             bv*[height<={max_height}][vcodec^=avc1]+ba[acodec^=mp4a]/\
             bv*[height<={max_height}][vcodec^=avc1]+ba[ext=m4a]/\
             bv*[height<={max_height}][vcodec^=avc1]+ba/\
             bv*[height<={max_height}][vcodec^=h264]+ba[acodec^=mp4a]/\
             bv*[height<={max_height}][vcodec^=h264]+ba[ext=m4a]/\
             bv*[height<={max_height}][vcodec^=h264]+ba/\
             bv*[height<={max_height}][vcodec^=vp9.2]+ba[acodec^=mp4a]/\
             bv*[height<={max_height}][vcodec^=vp9.2]+ba[ext=m4a]/\
             bv*[height<={max_height}][vcodec^=vp9.2]+ba/\
             bv*[height<={max_height}][vcodec^=vp9]+ba[acodec^=mp4a]/\
             bv*[height<={max_height}][vcodec^=vp9]+ba[ext=m4a]/\
             bv*[height<={max_height}][vcodec^=vp9]+ba/\
             bv*[height<={max_height}][vcodec^=av01]+ba[acodec^=mp4a]/\
             bv*[height<={max_height}][vcodec^=av01]+ba[ext=m4a]/\
             bv*[height<={max_height}][vcodec^=av01]+ba/\
             b[height<={max_height}]/\
             bv*[height<={max_height}]+ba[acodec^=mp4a]/\
             bv*[height<={max_height}]+ba[ext=m4a]/\
             bv*[height<={max_height}]+ba/bv*+ba[acodec^=mp4a]/\
             bv*+ba[ext=m4a]/bv*+ba/b",
            self.preferred_codec_selector(true),
        )
    }
}

static RUNTIME_YTDLP_SETTINGS: OnceLock<Mutex<Option<YtdlpSettings>>> = OnceLock::new();

fn runtime_ytdlp_settings() -> &'static Mutex<Option<YtdlpSettings>> {
    RUNTIME_YTDLP_SETTINGS.get_or_init(|| Mutex::new(None))
}

fn load_runtime_settings() -> Option<YtdlpSettings> {
    runtime_ytdlp_settings()
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

pub(crate) fn apply_runtime_settings(settings: YtdlpSettings) -> YtdlpSettings {
    // Cache the user's choice, so auto mode can pick up a later install or PATH change.
    if let Ok(mut guard) = runtime_ytdlp_settings().lock() {
        *guard = Some(settings.clone());
    }
    settings.with_resolved_binary()
}

pub(crate) fn resolve(app: &AppHandle) -> YtdlpSettings {
    load_runtime_settings().unwrap_or_else(|| {
        let max_height = crate::store::ui_state_store::load_ytdl_max_height(app);
        YtdlpSettings::new(
            crate::store::ui_state_store::load_ytdl_path(app).ok().flatten(),
            crate::store::ui_state_store::load_ytdl_cookies_from_browser(app),
            YtdlpFormatSettings {
                max_height,
                video_codec: crate::store::ui_state_store::load_ytdl_video_codec(app),
            },
        )
    }).with_resolved_binary()
}

#[cfg(test)]
mod tests {
    use super::YtdlpFormatSettings;

    #[test]
    fn playback_selector_prefers_h264_at_the_requested_height() {
        let selector = YtdlpFormatSettings::default().selector();
        let h264 = selector.find("height=1080][vcodec^=avc1").expect("H.264 selector");
        let av1 = selector.find("height=1080][vcodec^=av01").expect("AV1 selector");
        let lower_h264 = selector
            .find("height<=1080][vcodec^=avc1")
            .expect("lower-resolution H.264 fallback");

        assert!(h264 < av1);
        assert!(av1 < lower_h264);
    }

    #[test]
    fn cast_selector_prefers_aac_before_generic_audio() {
        let selector = YtdlpFormatSettings::default().cast_selector();
        assert!(selector.contains("ba[acodec^=mp4a]"));
        assert!(selector.contains("ba[ext=m4a]"));
        assert!(selector.contains("+ba/"));
        assert!(selector.contains("height<=1080"));
        assert!(selector.starts_with(
            "bv*[height=1080][vcodec^=avc1]+ba[acodec^=mp4a]/"
        ));
    }
}
