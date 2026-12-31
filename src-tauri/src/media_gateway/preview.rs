//! Separate from stream reads so a missing image cannot trigger media recovery
//! or affect the player's bandwidth meter. The shared client disables redirects.
use super::http::client::build_client;
use std::time::Duration;

const MAX_BYTES: usize = 2 * 1024 * 1024;

pub(crate) async fn fetch_preview_sheet(app: Option<&tauri::AppHandle>, url: url::Url) -> Option<Vec<u8>> {
    let client = build_client(app, None, false).ok()?;
    let bilibili = url.domain().is_some_and(|host| host.ends_with(".hdslb.com"));
    let mut request = client.get(url).timeout(Duration::from_secs(5));
    if bilibili {
        request = request.header(reqwest::header::REFERER, "https://www.bilibili.com/")
            .header(reqwest::header::USER_AGENT, "Mozilla/5.0");
    }
    let mut response = request.send().await.ok()?;
    if response.status() != reqwest::StatusCode::OK
        || response.content_length().is_some_and(|size| size > MAX_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_BYTES { return None; }
        bytes.extend_from_slice(&chunk);
    }
    is_sheet_image(&bytes).then_some(bytes)
}

// Do not infer the image type from the URL. Some .jpg responses are WebP.
fn is_sheet_image(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8, 0xff])
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

#[test]
fn accepts_jpeg_and_webp_but_not_error_pages_or_other_riff_data() {
    assert!(is_sheet_image(b"RIFFabcdWEBPVP8 "));
    assert!(is_sheet_image(b"\xff\xd8\xff\xe0"));
    assert!(!is_sheet_image(b"<html>"));
    assert!(!is_sheet_image(b"RIFF"));
    assert!(!is_sheet_image(b"RIFFabcdWAVE"));
}
