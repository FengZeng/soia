//! Bilibili video pages can represent a single video, a multipart video or
//! one episode in a collection. Keep only stable video page URLs in playlists.
//! The normal yt-dlp playback path resolves each selected page on demand.
use crate::core::playlist_service::{PreparedPlaylist, PreparedPlaylistEntry};
use reqwest::{header, Client};
use serde_json::Value;
use std::{collections::HashSet, time::Duration};
use url::Url;

mod preview;
pub(crate) use preview::fetch_preview;

const VIEW_API: &str = "https://api.bilibili.com/x/web-interface/view";
const PARTS_API: &str = "https://api.bilibili.com/x/player/pagelist";
const COLLECTION_API: &str = "https://api.bilibili.com/x/polymer/web-space/seasons_archives_list";
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;

enum Page {
    Video { id: String, part: u32 },
    Collection { mid: u64, season: u64 },
    Share { code: String, part: Option<u32> },
}

pub(crate) enum Selection {
    Video(String),
    Playlist { playlist: PreparedPlaylist, current: usize },
}

fn bvid(id: &str) -> bool {
    id.len() == 12 && id.starts_with("BV") && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn number(value: &str) -> Option<u64> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok().filter(|n| *n > 0)
}

// Resolve old AV links offline as well. The BV encoding permutes nine
// base-58 digits of the 51-bit archive number. Keep src/utils/bilibili.ts in sync.
fn video_id(value: &str) -> Option<String> {
    if bvid(value) {
        return Some(value.to_owned());
    }
    let aid = number(value.strip_prefix("av")?)?;
    const LIMIT: u64 = 1 << 51;
    const DIGITS: &[u8; 58] = b"FcwAPNKTMug3GV5Lj7EJnHpWsx4tb8haYeviqBz6rkCy12mUSDQX9RdoZf";
    if aid >= LIMIT {
        return None;
    }
    let mut encoded = (aid | LIMIT) ^ 23_442_827_791_579;
    let mut id = *b"BV1000000000";
    for index in [11, 10, 3, 8, 4, 6, 5, 7, 9] {
        id[index] = DIGITS[(encoded % 58) as usize];
        encoded /= 58;
    }
    String::from_utf8(id.to_vec()).ok()
}

fn part_number(value: &str) -> Option<u32> {
    u32::try_from(number(value)?).ok()
}

fn parse(url: &Url) -> Option<Page> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty() || url.password().is_some() || url.port().is_some()
    {
        return None;
    }
    let path = url.path().trim_matches('/');
    let query = |name: &str| url.query_pairs().filter(|(key, _)| key == name).last().map(|(_, v)| v);
    let part = url.query_pairs().filter(|(key, _)| key == "p")
        .filter_map(|(_, value)| part_number(&value)).last();
    match url.host_str()? {
        "bilibili.com" | "www.bilibili.com" | "m.bilibili.com" => {
            let id = video_id(path.strip_prefix("video/")?)?;
            Some(Page::Video { id, part: part.unwrap_or(1) })
        }
        "space.bilibili.com" => {
            let (uid, route) = path.split_once('/')?;
            let season = if route == "channel/collectiondetail" {
                number(&query("sid")?)?
            } else {
                if query("type").is_some_and(|kind| kind != "season") {
                    return None;
                }
                number(route.strip_prefix("lists/")?)?
            };
            Some(Page::Collection { mid: number(uid)?, season })
        }
        "b23.tv" if !path.is_empty() && path.bytes().all(|b| b.is_ascii_alphanumeric()) => {
            Some(Page::Share { code: path.to_owned(), part })
        }
        _ => None,
    }
}

fn video_url(id: &str, part: u32) -> String {
    let url = format!("https://www.bilibili.com/video/{id}");
    if part > 1 {
        format!("{url}?p={part}")
    } else {
        url
    }
}

fn is_cdn_subdomain(url: &Url, suffix: &str) -> bool {
    if url.scheme() != "https" || url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    // Url normalizes DNS case and the default port. Match whole DNS labels,
    // excluding the zone apex, empty labels and malformed subdomains.
    let Some(host) = url.domain().filter(|host| host.len() <= 253) else { return false; };
    let Some(prefix) = host.strip_suffix(suffix).and_then(|s| s.strip_suffix('.')) else { return false; };
    prefix.split('.').all(|label| {
        !label.is_empty() && label.len() <= 63 && !label.starts_with('-') && !label.ends_with('-')
            && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

pub(crate) fn is_video_cdn(url: &Url) -> bool {
    is_cdn_subdomain(url, "bilivideo.com")
}

pub(crate) fn is_redirect_cdn(url: &Url) -> bool {
    is_cdn_subdomain(url, "nexitech.cn")
}

pub(crate) fn is_page(source: &str) -> bool {
    Url::parse(source.trim()).ok().and_then(|url| parse(&url)).is_some()
}

pub(crate) fn video_identity(source: &str) -> Option<(String, u32)> {
    let Page::Video { id, part } = parse(&Url::parse(source.trim()).ok()?)? else { return None; };
    Some((id, part))
}

// A bare URL and ?p=1 represent the same part in history and playlists.
pub(crate) fn video_key(source: &str) -> Option<String> {
    let (id, part) = video_identity(source)?;
    Some(video_url(&id, part))
}

#[cfg(desktop)]
fn part_id(id: &str, part: u32) -> String {
    format!("bili.{id}.p{part}")
}

#[cfg(desktop)]
pub(crate) fn download_id(source: &str) -> Option<String> {
    let (id, part) = video_identity(source)?;
    Some(part_id(&id, part))
}

#[cfg(desktop)]
pub(crate) fn is_download_id(id: &str) -> bool {
    let Some((video, part)) = id.strip_prefix("bili.").and_then(|s| s.split_once(".p")) else {
        return false;
    };
    let Some(part) = part_number(part) else { return false; };
    bvid(video) && part_id(video, part) == id
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn page_number(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|n| *n > 0)
}

fn select(
    name: &str,
    items: Vec<(String, String)>,
    requested: Option<&str>,
) -> Option<Selection> {
    // Equal timestamps leave order_index authoritative in the default "added" sort.
    let added_at = crate::store::media_db::now_millis();
    let entries: Vec<_> = items.into_iter()
        .map(|(path, title)| PreparedPlaylistEntry {
            path, title: Some(title), artwork_ref: None, added_at,
        })
        .collect();
    let current = match requested {
        Some(key) => entries.iter().position(|entry| entry.path == key)?,
        None => 0,
    };
    if entries.len() < 2 {
        return entries.first().map(|entry| Selection::Video(entry.path.clone()));
    }
    let playlist = PreparedPlaylist { name: name.to_owned(), entries };
    Some(Selection::Playlist { playlist, current })
}

fn append_parts(
    items: &mut Vec<(String, String)>,
    id: &str,
    title: &str,
    pages: &[Value],
    in_collection: bool,
) -> Option<()> {
    for (index, page) in pages.iter().enumerate() {
        let n = page_number(&page["page"])?;
        // The extractor indexes the pages array with p - 1.
        if n as usize != index + 1 {
            return None;
        }
        let label = match (pages.len(), in_collection, text(&page["part"])) {
            (1, _, _) => title.to_owned(),
            (_, true, Some(part)) if part != title => format!("{title} · P{n:02} · {part}"),
            (_, true, _) => format!("{title} · P{n:02}"),
            (_, false, part) => format!("P{n:02} · {}", part.unwrap_or(title)),
        };
        items.push((video_url(id, n), label));
    }
    Some(())
}

fn multipart(id: &str, title: &str, pages: &[Value], part: u32) -> Option<Selection> {
    if pages.len() < 2 {
        return None;
    }
    let mut items = Vec::with_capacity(pages.len());
    append_parts(&mut items, id, title, pages, false)?;
    select(title, items, Some(&video_url(id, part)))
}

fn episode_pages<'a>(view: &'a Value, episode: &'a Value, id: &str) -> Option<&'a [Value]> {
    let current = text(&view["bvid"]) == Some(id);
    // arc.videos is often zero even for multipart episodes.
    let declared = page_number(&episode["arc"]["videos"])
        .or_else(|| page_number(&episode["videos"]))
        .or_else(|| if current { page_number(&view["videos"]) } else { None });
    let pages = episode["pages"].as_array().filter(|pages| !pages.is_empty())
        .or_else(|| if current { view["pages"].as_array().filter(|p| !p.is_empty()) } else { None });
    if let Some(pages) = pages {
        return declared.is_none_or(|n| n as usize == pages.len()).then_some(pages.as_slice());
    }
    // Older responses sometimes expose only "page". A multipart episode
    // also exposes its first page here, so page=1 alone is insufficient.
    let page = &episode["page"];
    let covers_whole_video = page["duration"].as_u64()
        .is_some_and(|duration| duration > 0 && episode["arc"]["duration"].as_u64() == Some(duration));
    if declared == Some(1) || (declared.is_none() && covers_whole_video) {
        return Some(std::slice::from_ref(page));
    }
    None
}

// A single view response includes every section, episode and part. The space
// listing alone only identifies submissions, even for a video with hundreds of parts.
fn season_selection(
    view: &Value,
    requested: Option<&str>,
    fallback_name: &str,
    expected: Option<&HashSet<&str>>,
) -> Option<Selection> {
    let season = &view["ugc_season"];
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for section in season["sections"].as_array()? {
        for episode in section["episodes"].as_array()? {
            let bv = text(&episode["bvid"]).filter(|id| bvid(id))?;
            if !seen.insert(bv) || expected.is_some_and(|ids| !ids.contains(bv)) {
                return None;
            }
            let title = text(&episode["title"])
                .or_else(|| text(&episode["page"]["part"]))
                .or_else(|| text(&episode["arc"]["title"]))
                .unwrap_or(bv);
            let pages = episode_pages(view, episode, bv)?;
            append_parts(&mut items, bv, title, pages, true)?;
        }
    }
    if season["ep_count"].as_u64()? != seen.len() as u64
        || expected.is_some_and(|ids| ids.len() != seen.len())
    {
        return None;
    }
    select(text(&season["title"]).unwrap_or(fallback_name), items, requested)
}

async fn metadata(request: reqwest::RequestBuilder) -> Result<Value, &'static str> {
    let mut response = request.send().await.map_err(|_| "request failed")?;
    if !response.status().is_success() {
        return Err("HTTP error");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "incomplete response")? {
        if bytes.len() + chunk.len() > MAX_METADATA_BYTES {
            return Err("response too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut result: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid JSON")?;
    if result["code"] != 0 || result["data"].is_null() {
        return Err("metadata unavailable");
    }
    Ok(result["data"].take())
}

fn video_request(client: &Client, api: &str, id: &str) -> reqwest::RequestBuilder {
    client.get(api)
        .header(header::REFERER, "https://www.bilibili.com/")
        .query(&[("bvid", id)])
}

async fn video(client: &Client, id: &str, part: u32) -> Option<Selection> {
    match metadata(video_request(client, VIEW_API, id)).await {
        Ok(view) => {
            let bv = text(&view["bvid"]).filter(|bv| bvid(bv))?;
            if id != bv {
                return None;
            }
            let title = text(&view["title"]).unwrap_or(bv);
            let pages = view["pages"].as_array().map(Vec::as_slice).unwrap_or_default();
            let count = page_number(&view["videos"]).map(|n| n as usize);
            let fallback;
            let pages = if pages.is_empty() || count.is_some_and(|n| n != pages.len()) {
                fallback = metadata(video_request(client, PARTS_API, bv)).await.ok()?;
                fallback.as_array().filter(|pages| count.is_none_or(|n| n == pages.len()))?.as_slice()
            } else {
                pages
            };
            // Opening a multipart submission selects its own parts even if it
            // also belongs to a larger collection.
            if pages.len() > 1 {
                return multipart(bv, title, pages, part);
            }
            if part != 1 || pages.is_empty() {
                return None;
            }
            match season_selection(&view, Some(&video_url(bv, 1)), "Bilibili", None) {
                Some(selection @ Selection::Playlist { .. }) => Some(selection),
                // A single remaining episode is still the original video.
                _ => None,
            }
        }
        Err(reason) => {
            // The smaller page list can remain available when video details are restricted.
            log::debug!("Bilibili video details unavailable: {reason}");
            let pages = metadata(video_request(client, PARTS_API, id)).await.ok()?;
            multipart(id, id, pages.as_array()?, part)
        }
    }
}

// A direct collection URL has no current episode. Check membership across all
// archive pages, then use a member's view for creator-defined order and parts.
async fn collection(client: &Client, mid: u64, season: u64) -> Result<Selection, &'static str> {
    let referer = format!("https://space.bilibili.com/{mid}/lists/{season}?type=season");
    let mut ids = Vec::new();
    let mut expected_total = None;
    let mut name = None;
    let mut page = 1;
    loop {
        let data = metadata(client.get(COLLECTION_API).header(header::REFERER, &referer).query(&[
            ("mid", mid), ("season_id", season), ("page_num", page), ("page_size", 30),
        ])).await?;
        let total = data["page"]["total"].as_u64().ok_or("missing collection size")?;
        let archives = data["archives"].as_array().ok_or("missing collection entries")?;
        if archives.is_empty() || data["page"]["page_num"].as_u64() != Some(page)
            || data["meta"]["season_id"].as_u64() != Some(season)
            || total != *expected_total.get_or_insert(total)
        {
            return Err("unexpected collection page");
        }
        if page == 1 {
            name = text(&data["meta"]["title"]).or_else(|| text(&data["meta"]["name"])).map(str::to_owned);
        }
        for video in archives {
            let id = text(&video["bvid"]).filter(|id| bvid(id)).ok_or("invalid collection entry")?;
            ids.push(id.to_owned());
        }
        if ids.len() as u64 > total {
            return Err("unexpected collection size");
        }
        if ids.len() as u64 == total {
            break;
        }
        page += 1;
    }
    let expected: HashSet<_> = ids.iter().map(String::as_str).collect();
    if expected.len() != ids.len() {
        return Err("duplicate collection entries");
    }
    // A restricted first member may not expose its collection. Try a second
    // member, but never make a separate request for every submission or part.
    for id in ids.iter().take(2) {
        let Ok(view) = metadata(video_request(client, VIEW_API, id)).await else { continue; };
        if view["ugc_season"]["id"].as_u64() != Some(season) {
            continue;
        }
        if let Some(selection) = season_selection(
            &view, None, name.as_deref().unwrap_or("Bilibili"), Some(&expected),
        ) {
            return Ok(selection);
        }
    }
    Err("incomplete collection details")
}

fn metadata_client(app: Option<&tauri::AppHandle>) -> Result<Client, String> {
    let builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .user_agent("Mozilla/5.0");
    let builder = match app {
        Some(app) => crate::network::proxy::configure_client_builder(app, builder)?,
        None => builder,
    };
    builder.build().map_err(|error| error.to_string())
}

pub(crate) async fn resolve(app: &tauri::AppHandle, source: &str) -> Result<Option<Selection>, String> {
    let Ok(url) = Url::parse(source) else { return Ok(None); };
    let Some(mut page) = parse(&url) else { return Ok(None); };
    let client = match metadata_client(Some(app)) {
        Ok(client) => client,
        Err(_) if matches!(page, Page::Collection { .. }) => {
            return Err("Could not create the Bilibili metadata client.".to_string());
        }
        // Discovery is optional for ordinary video and share links. Leave
        // the original URL to the configured extractor if setup failed.
        Err(_) => return Ok(None),
    };
    if let Page::Share { ref code, part } = page {
        // Do not forward the original query or follow arbitrary redirect targets.
        let target = client.get(format!("https://b23.tv/{code}")).send().await.ok()
            .filter(|r| r.status().is_redirection())
            .and_then(|r| Url::parse(r.headers().get(header::LOCATION)?.to_str().ok()?).ok());
        page = match target.as_ref().and_then(parse) {
            Some(Page::Video { id, part: n }) => Page::Video { id, part: part.unwrap_or(n) },
            Some(collection @ Page::Collection { .. }) => collection,
            _ => return Ok(None),
        };
    }
    match page {
        Page::Video { id, part } => {
            let selection = tokio::time::timeout(Duration::from_secs(6), video(&client, &id, part))
                .await.ok().flatten();
            Ok(Some(selection.unwrap_or_else(|| Selection::Video(video_url(&id, part)))))
        }
        Page::Collection { mid, season } => {
            let result = tokio::time::timeout(Duration::from_secs(20), collection(&client, mid, season))
                .await.unwrap_or(Err("timeout"));
            result.map(Some).map_err(|reason| {
                log::warn!("Bilibili collection discovery failed: {reason}");
                "Could not load the Bilibili collection. Check the link and try again.".to_string()
            })
        }
        Page::Share { .. } => unreachable!(),
    }
}
