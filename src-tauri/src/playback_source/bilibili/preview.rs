//! Public videoshot metadata for one resolved Bilibili part.
use super::{bvid, is_cdn_subdomain, metadata, metadata_client, page_number, video_request, PARTS_API};
use crate::ytdlp::storyboard::{Storyboard, MAX_SHEET_PIXELS};
use serde::Deserialize;
use serde_json::Value;
use url::Url;

const SHOT_API: &str = "https://api.bilibili.com/x/player/videoshot";

pub(crate) async fn fetch_preview(
    app: Option<&tauri::AppHandle>, id: &str, part: u32,
) -> Option<Storyboard> {
    if !bvid(id) || part == 0 { return None; }
    let client = metadata_client(app).ok()?;
    let pages = metadata(video_request(&client, PARTS_API, id)).await.ok()?;
    let cid = part_cid(&pages, part)?;
    let request = video_request(&client, SHOT_API, id).query(&[("cid", cid), ("index", 1)]);
    let data = metadata(request).await.ok()?;
    parse_shot(data, cid)
}

fn part_cid(pages: &Value, part: u32) -> Option<u64> {
    // yt-dlp uses the same one-based page position. Never substitute P1.
    let page = pages.as_array()?.get(part.checked_sub(1)? as usize)?;
    if page_number(&page["page"])? != part { return None; }
    page["cid"].as_u64().filter(|cid| *cid > 0)
}

#[derive(Deserialize)]
struct VideoShot {
    img_x_len: u32,
    img_y_len: u32,
    img_x_size: u32,
    img_y_size: u32,
    image: Vec<String>,
    index: Vec<u32>,
}

fn parse_shot(data: Value, cid: u64) -> Option<Storyboard> {
    let VideoShot {
        img_x_len: columns, img_y_len: rows, img_x_size: width, img_y_size: height,
        image, mut index,
    } = serde_json::from_value(data).ok()?;
    // The API includes an initial zero before the first tile's zero timestamp.
    // Later equal seconds still describe distinct cells, even across sheets.
    if index.starts_with(&[0, 0]) { index.remove(0); }

    // HD sheets can be 4800×2700. Request an exact integer reduction from
    // the CDN so cell boundaries remain integral, including a short last sheet.
    let cells = columns.checked_mul(rows)?;
    let pixels = width.checked_mul(height)?.checked_mul(cells)?;
    let scale = (1..=width.min(height)).find(|&scale| {
        width % scale == 0 && height % scale == 0 && pixels / scale / scale <= MAX_SHEET_PIXELS
    })?;
    let (width, height) = (width / scale, height / scale);
    let resize = (scale > 1).then_some(width.checked_mul(columns)?);
    let sheets = image.iter().map(|raw| sheet_url(raw, cid, resize)).collect::<Option<Vec<_>>>()?;
    Storyboard::from_bilibili(width, height, columns, rows, index, sheets)
}

fn sheet_url(raw: &str, cid: u64, resize: Option<u32>) -> Option<Url> {
    if raw.len() > 8192 { return None; }
    let mut url = if raw.starts_with("//") {
        Url::parse(&format!("https:{raw}")).ok()?
    } else {
        Url::parse(raw).ok()?
    };
    if !is_cdn_subdomain(&url, "hdslb.com") || url.fragment().is_some() { return None; }
    let host = url.domain()?.strip_suffix(".hdslb.com")?;
    let name = if host == "bimp" {
        url.path().strip_prefix("/videoshotpvhdboss/")?
    } else {
        let number = host.strip_prefix('i')?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) { return None; }
        url.path().strip_prefix("/bfs/videoshot/")?
    };
    let stem = name.strip_suffix(".jpg")?;
    if !stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        || stem.split(['_', '-']).next()?.parse::<u64>().ok()? != cid
    {
        return None;
    }
    if let Some(width) = resize {
        url.set_path(&format!("{}@{width}w.webp", url.path()));
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ytdlp::storyboard::PreviewTier;
    use serde_json::json;

    #[test]
    fn matches_the_requested_part_by_position_and_page_number() {
        let pages = json!([{"page":1, "cid":11}, {"page":2, "cid":4294967297_u64}]);
        assert_eq!(part_cid(&pages, 2), Some(4294967297));
        assert_eq!(part_cid(&pages, 0), None);
        assert_eq!(part_cid(&pages, 3), None);
        assert_eq!(part_cid(&json!([{"page":2,"cid":22},{"page":1,"cid":11}]), 2), None);
        assert_eq!(part_cid(&json!([{"page":1,"cid":0}]), 1), None);
    }

    #[test]
    fn old_sheets_keep_original_size_and_repeated_timestamps() {
        let board = parse_shot(json!({
            "img_x_len":10, "img_y_len":10, "img_x_size":160, "img_y_size":90,
            "image":["//i0.hdslb.com/bfs/videoshot/6652099.jpg"],
            "index":[0, 0, 0, 11, 11, 21]
        }), 6652099).unwrap();
        let layout = serde_json::to_value(board.layout()).unwrap();
        assert_eq!(layout["timestamps"], json!([0, 0, 11, 11, 21]));
        assert_eq!(layout["width"], 160);
        assert_eq!(board.sheet(PreviewTier::Detail, 0).unwrap().as_str(),
            "https://i0.hdslb.com/bfs/videoshot/6652099.jpg");
    }

    #[test]
    fn high_resolution_sheets_use_a_bounded_integral_tile_size() {
        let index: Vec<_> = std::iter::once(0).chain(0..168).collect();
        let board = parse_shot(json!({
            "img_x_len":10, "img_y_len":10, "img_x_size":480, "img_y_size":270,
            "image":["//bimp.hdslb.com/videoshotpvhdboss/1021176743_hmc7tb-0001.jpg",
                     "//bimp.hdslb.com/videoshotpvhdboss/1021176743_hmc7tb-0002.jpg"],
            "index":index
        }), 1021176743).unwrap();
        let layout = serde_json::to_value(board.layout()).unwrap();
        assert_eq!(layout["width"], 240);
        assert_eq!(layout["height"], 135);
        assert_eq!(layout["frameCount"], 168);
        assert_eq!(board.sheet(PreviewTier::Detail, 1).unwrap().as_str(),
            "https://bimp.hdslb.com/videoshotpvhdboss/1021176743_hmc7tb-0002.jpg@2400w.webp");
    }

    #[test]
    fn rejects_mismatched_parts_and_unexpected_image_routes() {
        for raw in [
            "http://i0.hdslb.com/bfs/videoshot/42.jpg",
            "https://i0.hdslb.com:444/bfs/videoshot/42.jpg",
            "https://i0.hdslb.com.example/bfs/videoshot/42.jpg",
            "//example.hdslb.com/bfs/videoshot/42.jpg",
            "//i0.hdslb.com/bfs/archive/42.jpg",
            "//i0.hdslb.com/bfs/videoshot/421.jpg",
            "//bimp.hdslb.com/videoshotpvhdboss/43_abc-0001.jpg",
        ] {
            assert!(sheet_url(raw, 42, None).is_none(), "{raw}");
        }
    }

    #[test]
    fn missing_or_inconsistent_timing_disables_preview() {
        let mut shot = json!({
            "img_x_len":2, "img_y_len":2, "img_x_size":160, "img_y_size":90,
            "image":["//i0.hdslb.com/bfs/videoshot/42.jpg"]
        });
        for index in [json!(null), json!([]), json!([2, 3]), json!([0, 0, 3, 2]), json!([0, 0, 1, 2, 3, 4])] {
            shot["index"] = index;
            assert!(parse_shot(shot.clone(), 42).is_none());
        }
    }
}
