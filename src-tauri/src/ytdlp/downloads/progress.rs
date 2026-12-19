#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "stage", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[cfg_attr(not(desktop), allow(dead_code))]
pub(crate) enum YoutubeDownloadProgress {
    Downloading {
        #[serde(skip_serializing_if = "Option::is_none")]
        track: Option<DownloadTrack>,
        #[serde(skip_serializing_if = "Option::is_none")]
        downloaded_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        speed_bytes_per_second: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        eta_seconds: Option<f64>,
    },
    Merging,
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(not(desktop), allow(dead_code))]
pub(crate) enum DownloadTrack {
    Video,
    Audio,
}

#[cfg(desktop)]
mod desktop {
    use std::process::Command;
    use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

    use super::{DownloadTrack, YoutubeDownloadProgress};

    const PROGRESS_PREFIX: &str = "__SOIA_YTDLP_PROGRESS__ ";
    const DOWNLOAD_TEMPLATE: &str = concat!(
        r#"{"type":"download","status":%(progress.status|null)j,"vcodec":%(info.vcodec|null)j,"acodec":%(info.acodec|null)j,"#,
        r#""downloadedBytes":%(progress.downloaded_bytes|null)j,"totalBytes":%(progress.total_bytes|null)j,"#,
        r#""totalBytesEstimate":%(progress.total_bytes_estimate|null)j,"speed":%(progress.speed|null)j,"eta":%(progress.eta|null)j}"#,
    );
    const POSTPROCESS_TEMPLATE: &str =
        r#"{"type":"postprocess","status":%(progress.status|null)j,"postprocessor":%(progress.postprocessor|null)j}"#;

    pub(in crate::ytdlp::downloads) fn enable_progress(command: &mut Command) {
        command.args(["--progress", "--newline", "--progress-delta", "0.4"])
            .arg("--progress-template").arg(format!("download:{PROGRESS_PREFIX}{DOWNLOAD_TEMPLATE}"))
            .arg("--progress-template").arg(format!("postprocess:{PROGRESS_PREFIX}{POSTPROCESS_TEMPLATE}"));
    }

    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
    enum ProgressLine {
        Download {
            status: String,
            vcodec: Option<String>,
            acodec: Option<String>,
            downloaded_bytes: Option<f64>,
            total_bytes: Option<f64>,
            total_bytes_estimate: Option<f64>,
            speed: Option<f64>,
            eta: Option<f64>,
        },
        Postprocess {
            status: String,
            postprocessor: String,
        },
    }

    fn non_negative(value: Option<f64>) -> Option<f64> {
        value.filter(|value| value.is_finite() && *value >= 0.0)
    }

    fn parse_progress(line: &[u8]) -> Option<YoutubeDownloadProgress> {
        let frame = line.strip_prefix(PROGRESS_PREFIX.as_bytes())?;
        match serde_json::from_slice::<ProgressLine>(frame).ok()? {
            ProgressLine::Download {
                status, vcodec, acodec, downloaded_bytes, total_bytes, total_bytes_estimate, speed, eta,
            } if matches!(status.as_str(), "downloading" | "finished") => {
                let track = match (vcodec.as_deref(), acodec.as_deref()) {
                    (Some("none"), Some(audio)) if audio != "none" => Some(DownloadTrack::Audio),
                    (Some(video), Some("none")) if video != "none" => Some(DownloadTrack::Video),
                    _ => None,
                };
                let actual_total = non_negative(total_bytes).filter(|value| *value > 0.0);
                let estimated_total = non_negative(total_bytes_estimate).filter(|value| *value > 0.0);
                let downloaded = non_negative(downloaded_bytes)
                    .or_else(|| if status == "finished" { actual_total } else { None });
                Some(YoutubeDownloadProgress::Downloading {
                    track,
                    downloaded_bytes: downloaded.map(|value| value as u64),
                    total_bytes: actual_total.or(estimated_total).map(|value| value as u64),
                    speed_bytes_per_second: non_negative(speed).filter(|value| *value > 0.0),
                    eta_seconds: non_negative(eta),
                })
            }
            ProgressLine::Postprocess { status, postprocessor }
                if status == "started" && postprocessor == "Merger" =>
            {
                Some(YoutubeDownloadProgress::Merging)
            }
            _ => None,
        }
    }

    pub(in crate::ytdlp::downloads) async fn read_progress(
        stdout: impl AsyncRead + Unpin,
        mut on_progress: impl FnMut(YoutubeDownloadProgress),
    ) -> std::io::Result<()> {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        while stdout.read_until(b'\n', &mut line).await? != 0 {
            if let Some(progress) = parse_progress(&line) {
                on_progress(progress);
            }
            line.clear();
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn parse(frame: &str) -> Option<YoutubeDownloadProgress> {
            parse_progress(format!("{PROGRESS_PREFIX}{frame}\r\n").as_bytes())
        }

        #[test]
        fn progress_reports_estimated_size_and_track_with_numeric_values() {
            let progress = parse(r#"{"type":"download","status":"downloading","acodec":"none","vcodec":"h264","downloadedBytes":512,"totalBytes":null,"totalBytesEstimate":1024,"speed":256.5,"eta":2}"#)
                .unwrap();

            assert_eq!(serde_json::to_value(progress).unwrap(), serde_json::json!({
                "stage": "downloading",
                "track": "video",
                "downloadedBytes": 512,
                "totalBytes": 1024,
                "speedBytesPerSecond": 256.5,
                "etaSeconds": 2.0,
            }));
        }

        #[test]
        fn missing_sizes_and_rates_are_optional() {
            let progress = parse(r#"{"type":"download","status":"downloading","acodec":"aac","vcodec":"h264","downloadedBytes":512,"totalBytes":null,"totalBytesEstimate":0,"speed":0,"eta":null}"#)
                .unwrap();

            assert_eq!(serde_json::to_value(progress).unwrap(), serde_json::json!({
                "stage": "downloading",
                "downloadedBytes": 512,
            }));
        }

        #[test]
        fn finishing_an_audio_track_reports_transfer_only_and_merging_starts_separately() {
            let progress = parse(r#"{"type":"download","status":"finished","acodec":"aac","vcodec":"none","totalBytes":1024}"#)
                .unwrap();

            assert_eq!(serde_json::to_value(progress).unwrap(), serde_json::json!({
                "stage": "downloading",
                "track": "audio",
                "downloadedBytes": 1024,
                "totalBytes": 1024,
            }));
            assert_eq!(
                parse(r#"{"type":"postprocess","status":"started","postprocessor":"Merger"}"#),
                Some(YoutubeDownloadProgress::Merging),
            );
            assert!(parse(r#"{"type":"postprocess","status":"finished","postprocessor":"Merger"}"#).is_none());
            assert!(parse(r#"{"type":"postprocess","status":"started","postprocessor":"MoveFiles"}"#).is_none());
        }

        #[test]
        fn unframed_output_and_invalid_updates_are_ignored() {
            assert!(parse_progress(br#"{"type":"postprocess","status":"started","postprocessor":"Merger"}"#).is_none());
            assert!(parse("invalid").is_none());
            assert!(parse(r#"{"type":"download","status":"error"}"#).is_none());
        }
    }
}

#[cfg(desktop)]
pub(super) use desktop::{enable_progress, read_progress};
