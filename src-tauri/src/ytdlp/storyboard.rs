//! Only the grid and timing go to the webview. The playback session owns the URLs.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use url::Url;

pub(crate) const MAX_SHEET_PIXELS: u32 = 4_194_304;

// YouTube includes its storyboard in the extraction result. A Bilibili part
// needs a separate lookup, deferred until the player commits the load.
#[derive(Clone)]
pub(crate) enum PreviewSource {
    Ready(Arc<Storyboard>),
    Bilibili { bvid: String, part: u32 },
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewGrid {
    width: u32,
    height: u32,
    columns: u32,
    rows: u32,
    frame_count: u32,
}

#[derive(Clone, Serialize)]
pub(crate) struct PreviewLayout {
    #[serde(flatten)]
    grid: PreviewGrid,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamps: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    medium: Option<PreviewGrid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overview: Option<PreviewGrid>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PreviewTier {
    Detail,
    Medium,
    Overview,
}

struct SheetSet {
    grid: PreviewGrid,
    fps: f64,
    sheets: Vec<Url>,
}

pub(crate) struct Storyboard {
    detail: SheetSet,
    timestamps: Option<Vec<u32>>,
    medium: Option<SheetSet>,
    overview: Option<SheetSet>,
}

impl Storyboard {
    pub(crate) fn from_bilibili(
        width: u32, height: u32, columns: u32, rows: u32, timestamps: Vec<u32>, sheets: Vec<Url>,
    ) -> Option<Self> {
        let frame_count = u32::try_from(timestamps.len()).ok()?;
        let grid = PreviewGrid { width, height, columns, rows, frame_count };
        if !grid.valid(sheets.len()) || timestamps.first() != Some(&0) || !timestamps.is_sorted() {
            return None;
        }
        Some(Self {
            detail: SheetSet { grid, fps: 0.0, sheets },
            timestamps: Some(timestamps),
            medium: None,
            overview: None,
        })
    }

    pub(super) fn from_youtube(id: &str, media: &Value) -> Option<Self> {
        let duration = media.get("duration")?.as_f64()?;
        if duration <= 0.0 || media.get("id").and_then(Value::as_str).is_some_and(|v| v != id) {
            return None;
        }
        let mut sets: Vec<_> = media.get("formats")?.as_array()?.iter()
            .filter_map(|format| Self::parse_grid(id, duration, format)).collect();
        let best = sets.iter().enumerate().max_by_key(|(_, set)| {
            (std::cmp::Reverse(set.grid.width.abs_diff(192)), set.grid.frame_count)
        })?.0;
        let detail = sets.swap_remove(best);
        sets.retain(|set| set.grid.width < detail.grid.width && set.sheets.first() != detail.sheets.first());
        // yt-dlp derives every tier's fps from the same duration. Compare the
        // actual sampling rate as well as the rounded frame count. Packing may differ.
        let aligned = sets.iter().enumerate()
            .filter(|(_, set)| set.grid.frame_count == detail.grid.frame_count
                && (set.fps - detail.fps).abs() <= detail.fps * 1e-6)
            .max_by_key(|(_, set)| set.grid.width)
            .map(|(index, _)| index);
        let medium = aligned.map(|index| sets.swap_remove(index));
        let overview = sets.into_iter()
            .filter(|set| set.sheets.len() == 1 && medium.as_ref().is_none_or(|m| {
                set.grid.width < m.grid.width && set.sheets.first() != m.sheets.first()
            }))
            .max_by_key(|set| (set.grid.frame_count, set.grid.width));
        log::debug!("YouTube preview tile={}x{} frames={} sheets={} medium_sheets={} overview={}",
            detail.grid.width, detail.grid.height, detail.grid.frame_count, detail.sheets.len(),
            medium.as_ref().map_or(0, |m| m.sheets.len()), overview.is_some());
        Some(Self { detail, timestamps: None, medium, overview })
    }

    pub(crate) fn layout(&self) -> PreviewLayout {
        PreviewLayout {
            grid: self.detail.grid,
            timestamps: self.timestamps.clone(),
            medium: self.medium.as_ref().map(|set| set.grid),
            overview: self.overview.as_ref().map(|set| set.grid),
        }
    }

    pub(crate) fn sheet(&self, tier: PreviewTier, index: usize) -> Option<Url> {
        let set = match tier {
            PreviewTier::Detail => &self.detail,
            PreviewTier::Medium => self.medium.as_ref()?,
            PreviewTier::Overview => self.overview.as_ref()?,
        };
        set.sheets.get(index).cloned()
    }

    fn parse_grid(id: &str, duration: f64, format: &Value) -> Option<SheetSet> {
        if format.get("protocol")? != "mhtml" || format.get("format_note")? != "storyboard" {
            return None;
        }
        let fragments = format.get("fragments")?.as_array()?;
        // yt-dlp computes fps as frame_count / duration. The last sheet can be partially full.
        let fps = format.get("fps")?.as_f64()?;
        let dimension = |key: &str| u32::try_from(format.get(key)?.as_u64()?).ok();
        let grid = PreviewGrid {
            width: dimension("width")?, height: dimension("height")?,
            columns: dimension("columns")?, rows: dimension("rows")?,
            frame_count: (fps * duration).round() as u32,
        };
        if !grid.valid(fragments.len()) { return None; }
        let prefix = format!("/sb/{id}/");
        let sheets = fragments.iter().map(|fragment| {
            let raw = fragment.get("url")?.as_str()?;
            if raw.len() > 8192 { return None; }
            let url = Url::parse(raw).ok()?;
            if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some()
                || url.port().is_some() || url.host_str() != Some("i.ytimg.com")
                || !url.path().starts_with(&prefix) || url.path().contains('$')
            {
                return None;
            }
            Some(url)
        }).collect::<Option<Vec<_>>>()?;
        Some(SheetSet { grid, fps, sheets })
    }
}

impl PreviewGrid {
    fn valid(self, sheets: usize) -> bool {
        (1..=640).contains(&self.width) && (1..=640).contains(&self.height)
            && (1..=32).contains(&self.columns) && (1..=32).contains(&self.rows)
            && self.width * self.height * self.columns * self.rows <= MAX_SHEET_PIXELS
            && (1..=2048).contains(&sheets)
            && self.frame_count.div_ceil(self.columns * self.rows) as usize == sheets
    }
}

#[cfg(test)]
pub(crate) use tests::preview_media_for_test;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::{PlaybackStatePublisher, PreviewSession};
    use crate::ytdlp::local_playback_media;
    use serde_json::json;

    const PAGE: &str = "https://youtu.be/X0-3a2B_yZ1";
    const ID: &str = "X0-3a2B_yZ1";

    fn sheet(index: u32) -> String {
        format!("https://i.ytimg.com/sb/{ID}/storyboard3_L2/M{index}.jpg?sqp=1&sigh=test")
    }

    async fn check_local_preview(page: &str) {
        let prefs = crate::ytdlp::YtdlpFormatSettings::default();
        let output = crate::ytdlp::run_ytdlp_command("yt-dlp", None, None, &prefs.selector(), page).unwrap();
        let data = crate::ytdlp::checked_output(output).unwrap();
        let json = serde_json::from_slice(&data.stdout).unwrap();
        let media = local_playback_media(page, &json, prefs, false).unwrap();
        let board = match media.preview.expect("no local preview source") {
            PreviewSource::Ready(board) => board,
            PreviewSource::Bilibili { bvid, part } => {
                let board = crate::playback_source::bilibili::fetch_preview(None, &bvid, part).await.unwrap();
                assert!(board.timestamps.is_some());
                Arc::new(board)
            }
        };
        let grid = board.detail.grid;
        println!("tile={}x{} frames={} sheets={}", grid.width, grid.height, grid.frame_count, board.detail.sheets.len());
        for (tier, set) in [(PreviewTier::Medium, board.medium.as_ref()), (PreviewTier::Detail, Some(&board.detail))] {
            let Some(set) = set else { continue };
            let last = set.sheets.len() - 1;
            for index in [0, last].into_iter().take(if last == 0 { 1 } else { 2 }) {
                let url = board.sheet(tier, index).unwrap();
                let bytes = crate::media_gateway::fetch_preview_sheet(None, url).await.unwrap();
                println!("{tier:?} sheet={index} bytes={} webp={}", bytes.len(), bytes.starts_with(b"RIFF"));
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires local yt-dlp and a public YouTube VOD with storyboards"]
    async fn local_youtube_preview() {
        check_local_preview(&std::env::var("SOIA_TEST_PAGE").unwrap()).await;
    }

    #[tokio::test]
    #[ignore = "requires local yt-dlp, Bilibili's public video APIs and image CDN"]
    async fn local_bilibili_preview() {
        for page in ["https://www.bilibili.com/video/BV1GJ411x7h7", "https://www.bilibili.com/video/BV1PY411e7J6?p=4"] {
            check_local_preview(page).await;
        }
    }

    fn sample() -> Value {
        json!({
            "id": ID, "duration": 127, "is_live": false,
            "formats": [
                {"protocol":"mhtml", "format_note":"storyboard", "format_id":"sb0",
                 "width":160, "height":90, "rows":5, "columns":5, "fps":26.0 / 127.0,
                 "fragments":[{"url":sheet(0)}, {"url":sheet(1)}]},
                {"protocol":"https", "url":"https://example.org/video.mp4",
                 "vcodec":"avc1", "acodec":"mp4a", "height":720}
            ]
        })
    }

    pub(crate) fn preview_media_for_test() -> crate::ytdlp::ResolvedMedia {
        local_playback_media(PAGE, &sample(), Default::default(), false).unwrap()
    }

    #[test]
    fn local_playback_keeps_sheets_private_and_scoped_to_the_committed_load() {
        let mut json = sample();
        let mut small = json["formats"][0].clone();
        small["width"] = json!(80);
        small["fps"] = json!(50.0 / 127.0);
        json["formats"].as_array_mut().unwrap().push(small);
        let media = local_playback_media(PAGE, &json, Default::default(), false).unwrap();
        assert_eq!(media.streams.len(), 1);
        assert_eq!(media.streams[0].url, "https://example.org/video.mp4");
        let preview = PreviewSession::new(media.preview.unwrap());
        let grid = preview.layout().unwrap();
        assert_eq!(serde_json::to_value(grid).unwrap(), json!({
            "width":160, "height":90, "rows":5, "columns":5, "frameCount":26
        }));

        let state = PlaybackStatePublisher::new();
        state.update(|s| {
            s.mpv_generation = 3;
            s.preview = Some(preview);
        });
        let (url, _) = state.preview_sheet(3, PreviewTier::Detail, 1).unwrap();
        assert_eq!(url.as_str(), sheet(1));
        assert!(state.preview_sheet(3, PreviewTier::Detail, 2).is_none());
        assert!(state.preview_sheet(2, PreviewTier::Detail, 0).is_none());
        state.update(|s| s.retire_local_media());
        assert!(state.preview_sheet(3, PreviewTier::Detail, 0).is_none());
    }

    #[test]
    fn replacing_and_stopping_playback_release_sheets_even_with_retained_gateway_tracks() {
        let state = PlaybackStatePublisher::new();
        let mut first = local_playback_media(PAGE, &sample(), Default::default(), false).unwrap();
        let Some(PreviewSource::Ready(board)) = &first.preview else { panic!() };
        let old = Arc::downgrade(board);
        state.update(|s| {
            s.mpv_generation = 1;
            s.preview = first.preview.take().map(PreviewSession::new);
        });
        assert!(old.upgrade().is_some());

        // Reopen the same URL with a fresh set of signed sheets. Keep both
        // sets of gateway tracks and retry tickets alive throughout the test.
        let mut refreshed = sample();
        refreshed["formats"][0]["fragments"][0]["url"] = json!(sheet(42));
        let mut second = local_playback_media(PAGE, &refreshed, Default::default(), true).unwrap();
        let Some(PreviewSource::Ready(board)) = &second.preview else { panic!() };
        let current = Arc::downgrade(board);
        state.update(|s| {
            s.mpv_generation = 2;
            s.preview = second.preview.take().map(PreviewSession::new);
        });
        assert!(old.upgrade().is_none());
        assert!(state.preview_sheet(1, PreviewTier::Detail, 0).is_none());
        let (url, lifetime) = state.preview_sheet(2, PreviewTier::Detail, 0).unwrap();
        assert_eq!(url.as_str(), sheet(42));

        state.update(|s| s.retire_local_media());
        assert!(lifetime.has_changed().is_err());
        assert!(current.upgrade().is_none());
        for media in [first, second] {
            media.streams[0].resolver_track.as_ref().unwrap().final_status(403);
            assert!(media.retry.unwrap().was_denied());
        }
    }

    #[test]
    fn medium_matches_sampling_even_when_packed_differently() {
        let grid = |width, height, side, frames: f64, start, count| {
            let fragments: Vec<_> = (start..start + count).map(|i| json!({ "url": sheet(i) })).collect();
            json!({
                "protocol":"mhtml", "format_note":"storyboard", "width":width, "height":height,
                "columns":side, "rows":side, "fps":frames / 2019.0, "fragments":fragments
            })
        };
        let mut media = json!({ "duration":2019, "formats":[
            grid(48, 27, 10, 100.0, 99, 1),
            grid(79, 45, 10, 203.0, 10, 3),
            grid(120, 68, 10, 203.3, 20, 3),
            grid(159, 90, 5, 203.0, 0, 9)
        ] });
        let board = Storyboard::from_youtube(ID, &media).unwrap();
        assert_eq!(serde_json::to_value(board.layout()).unwrap(), json!({
            "width":159, "height":90, "columns":5, "rows":5, "frameCount":203,
            "medium":{"width":79, "height":45, "columns":10, "rows":10, "frameCount":203},
            "overview":{"width":48, "height":27, "columns":10, "rows":10, "frameCount":100}
        }));
        assert_eq!(board.sheet(PreviewTier::Medium, 2).unwrap().as_str(), sheet(12));
        assert!(board.sheet(PreviewTier::Medium, 3).is_none());
        assert_eq!(board.sheet(PreviewTier::Detail, 8).unwrap().as_str(), sheet(8));
        assert_eq!(board.sheet(PreviewTier::Overview, 0).unwrap().as_str(), sheet(99));

        // Rounding to the same frame count alone is insufficient.
        media["formats"].as_array_mut().unwrap().remove(1);
        let board = Storyboard::from_youtube(ID, &media).unwrap();
        assert!(board.sheet(PreviewTier::Medium, 0).is_none());
        assert!(board.layout().overview.is_some());
    }

    #[test]
    fn overview_uses_its_own_timeline_even_for_single_sheet_clips() {
        let mut json = sample();
        let mut overview = json["formats"][0].clone();
        overview["width"] = json!(48);
        overview["height"] = json!(27);
        overview["columns"] = json!(10);
        overview["rows"] = json!(10);
        overview["fps"] = json!(100.0 / 127.0);
        overview["fragments"] = json!([{"url":sheet(99)}]);
        json["formats"].as_array_mut().unwrap().push(overview);
        let board = Storyboard::from_youtube(ID, &json).unwrap();
        assert_eq!(board.layout().grid.frame_count, 26);
        assert_eq!(board.layout().overview.unwrap().frame_count, 100);
        assert_eq!(board.sheet(PreviewTier::Overview, 0).unwrap().as_str(), sheet(99));
        assert_eq!(board.sheet(PreviewTier::Detail, 0).unwrap().as_str(), sheet(0));
        json["formats"][0]["fps"] = json!(25.0 / 127.0);
        json["formats"][0]["fragments"] = json!([{"url":sheet(0)}]);
        let board = Storyboard::from_youtube(ID, &json).unwrap();
        assert_eq!(board.sheet(PreviewTier::Overview, 0).unwrap().as_str(), sheet(99));
        assert_eq!(board.sheet(PreviewTier::Detail, 0).unwrap().as_str(), sheet(0));
        json["formats"][2]["fragments"] = json!([{"url":sheet(0)}]);
        let board = Storyboard::from_youtube(ID, &json).unwrap();
        assert!(board.layout().overview.is_none());
        assert!(board.sheet(PreviewTier::Overview, 0).is_none());
    }

    #[test]
    fn invalid_sheets_do_not_fail_playback_or_change_stream_selection() {
        for url in [
            "https://other.example/sb/X0-3a2B_yZ1/L1/M1.jpg",
            "https://i.ytimg.com/sb/other/L1/M1.jpg",
            "http://i.ytimg.com/sb/X0-3a2B_yZ1/L1/M1.jpg",
            "https://i.ytimg.com/sb/X0-3a2B_yZ1/L1/M$M.jpg",
        ] {
            let mut json = sample();
            json["formats"][0]["fragments"][1]["url"] = json!(url);
            let media = local_playback_media(PAGE, &json, Default::default(), false).unwrap();
            assert!(media.preview.is_none());
            assert!(media.retry.is_some());
            assert_eq!(media.streams[0].url, "https://example.org/video.mp4");
        }
    }

    #[test]
    fn ignores_incomplete_grids_and_skips_live_and_non_youtube_sources() {
        for (key, invalid) in [("columns", json!(0)), ("rows", json!(10000)), ("fps", json!(0.5)),
            ("fragments", json!([])), ("width", Value::Null)] {
            let mut json = sample();
            json["formats"][0][key] = invalid;
            assert!(Storyboard::from_youtube(ID, &json).is_none());
        }
        let mut json = sample();
        let other = local_playback_media("https://example.org/watch", &json, Default::default(), false).unwrap();
        assert!(other.retry.is_none() && other.preview.is_none());
        json["is_live"] = json!(true);
        let live = local_playback_media(PAGE, &json, Default::default(), false).unwrap();
        assert!(live.retry.is_none() && live.preview.is_none());
    }
}
