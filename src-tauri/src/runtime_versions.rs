use serde::Serialize;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeVersions {
    pub(crate) soia_version: &'static str,
    pub(crate) mpv_version: Option<String>,
    pub(crate) ffmpeg_version: Option<String>,
}

impl RuntimeVersions {
    pub(crate) fn new(mpv: Option<&str>, ffmpeg: Option<&str>) -> Self {
        let mpv_version = mpv.map(str::trim)
            .map(|value| value.strip_prefix("mpv ").unwrap_or(value).trim())
            .filter(|value| !value.is_empty());
        let ffmpeg_version = match ffmpeg.map(str::trim) {
            // FengZeng/mpv's Windows and Linux r24 builds of FFmpeg n8.1
            // embedded the parent repository's tag in av_version_info().
            Some("v0.41.0-r24") => Some("8.1"),
            Some("") | None => None,
            version => version,
        };
        Self {
            soia_version: env!("CARGO_PKG_VERSION"),
            mpv_version: mpv_version.map(str::to_owned),
            ffmpeg_version: ffmpeg_version.map(str::to_owned),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RuntimeVersions;
    use serde_json::json;

    #[test]
    fn reports_the_ffmpeg_release_for_the_mislabeled_r24_runtime() {
        let versions = RuntimeVersions::new(Some("mpv v0.41.0"), Some("v0.41.0-r24"));
        assert_eq!(serde_json::to_value(versions).unwrap(), json!({
            "soiaVersion": env!("CARGO_PKG_VERSION"),
            "mpvVersion": "v0.41.0",
            "ffmpegVersion": "8.1",
        }));
    }

    #[test]
    fn preserves_other_builds_and_handles_missing_properties_independently() {
        let versions = RuntimeVersions::new(None, Some(" 8.1.1-custom "));
        assert_eq!(versions.mpv_version, None);
        assert_eq!(versions.ffmpeg_version.as_deref(), Some("8.1.1-custom"));

        let versions = RuntimeVersions::new(Some(" 0.42.0 "), Some(" "));
        assert_eq!(versions.mpv_version.as_deref(), Some("0.42.0"));
        assert_eq!(versions.ffmpeg_version, None);
    }
}
