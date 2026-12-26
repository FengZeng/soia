//! Byte-range parsing and version checks shared by HTTP, AVIO and file backends.
use log::info;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG};
use reqwest::StatusCode;
use std::sync::atomic::{AtomicU8, Ordering};
use tauri::AppHandle;
use url::Url;

pub(super) const PARALLEL_RANGE_MIN_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const PARALLEL_RANGE_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const PARALLEL_RANGE_CONNECTIONS: usize = 3;
const PARALLEL_RANGE_SETTING_LABEL: &str = "NETWORK_PARALLEL_DOWNLOAD";

// Before settings load, downloads stay sequential. Report the initial setting
// once even when the loaded value is also disabled.
const UNINITIALIZED: u8 = 2;
static MEDIA_GATEWAY_PARALLEL_RANGE_ENABLED: AtomicU8 = AtomicU8::new(UNINITIALIZED);

#[derive(Clone, Copy)]
pub(super) struct ByteRange {
    pub(super) start: u64,
    pub(super) end: u64,
}

impl ByteRange {
    pub(super) fn chunk(start: u64, end: u64) -> Self {
        Self {
            start,
            end: start.saturating_add(PARALLEL_RANGE_CHUNK_BYTES - 1).min(end),
        }
    }

    pub(super) fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Clone)]
pub(super) struct ParallelRangePlan {
    pub(super) response_start: u64,
    pub(super) response_end: u64,
    pub(super) total_size: u64,
    pub(super) content_length: u64,
    pub(super) version: RangeVersion,
}

#[derive(Clone)]
pub(super) struct RangeVersion {
    pub(super) resolved_url: Url,
    pub(super) etag: HeaderValue,
}

// Safe to log even for signed URLs and opaque origin validators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RangeVersionMismatch {
    ChangedUrl,
    ChangedEtag,
    MissingEtag,
    MultipleEtags,
    WeakEtag,
    InvalidEtag,
    UnexpectedStatus(u16),
}

impl RangeVersion {
    fn response_etag(headers: &HeaderMap) -> Result<&HeaderValue, RangeVersionMismatch> {
        let values = headers.get_all(ETAG);
        let mut tags = values.iter();
        let etag = tags.next().ok_or(RangeVersionMismatch::MissingEtag)?;
        if tags.next().is_some() {
            return Err(RangeVersionMismatch::MultipleEtags);
        }
        let value = etag.as_bytes();
        if value.starts_with(b"W/") {
            return Err(RangeVersionMismatch::WeakEtag);
        }
        if value.len() < 2
            || !value.starts_with(b"\"")
            || !value.ends_with(b"\"")
            || value[1..value.len() - 1]
                .iter()
                .any(|&byte| byte <= b' ' || byte == b'"' || byte == 0x7f)
        {
            return Err(RangeVersionMismatch::InvalidEtag);
        }
        Ok(etag)
    }

    pub(super) fn from_response(resolved_url: &Url, headers: &HeaderMap) -> Option<Self> {
        Some(Self {
            resolved_url: resolved_url.clone(),
            etag: Self::response_etag(headers).ok()?.clone(),
        })
    }

    pub(super) fn check(
        &self,
        status: StatusCode,
        resolved_url: &Url,
        headers: &HeaderMap,
    ) -> Result<(), RangeVersionMismatch> {
        // A strong ETag identifies a version of a particular resource, including after redirects.
        if resolved_url != &self.resolved_url {
            return Err(RangeVersionMismatch::ChangedUrl);
        }
        if Self::response_etag(headers)? != &self.etag {
            return Err(RangeVersionMismatch::ChangedEtag);
        }
        if status != StatusCode::PARTIAL_CONTENT {
            return Err(RangeVersionMismatch::UnexpectedStatus(status.as_u16()));
        }
        Ok(())
    }

    pub(super) fn validate(
        &self,
        status: StatusCode,
        resolved_url: &Url,
        headers: &HeaderMap,
    ) -> Result<(), String> {
        self.check(status, resolved_url, headers).map_err(|_| {
            if status != StatusCode::PARTIAL_CONTENT {
                format!("upstream returned {status} for a conditional Range request")
            } else {
                "upstream resource changed during range requests".to_string()
            }
        })
    }
}

pub(crate) fn strong_etag(headers: &HeaderMap) -> Option<&HeaderValue> {
    RangeVersion::response_etag(headers).ok()
}

fn update_parallel_range(state: &AtomicU8, enabled: bool) -> bool {
    let value = u8::from(enabled);
    state.swap(value, Ordering::AcqRel) != value
}

pub(crate) fn set_parallel_range_enabled(enabled: bool) {
    if update_parallel_range(&MEDIA_GATEWAY_PARALLEL_RANGE_ENABLED, enabled) {
        info!("parallel range download {}", if enabled { "enabled" } else { "disabled" });
    }
}

pub(super) fn parallel_range_enabled() -> bool {
    MEDIA_GATEWAY_PARALLEL_RANGE_ENABLED.load(Ordering::Acquire) == 1
}

pub(super) fn initialize_parallel_range_setting(app_handle: &AppHandle) {
    let enabled = crate::store::ui_state_store::load_setting_value(
        app_handle,
        PARALLEL_RANGE_SETTING_LABEL,
    )
    .ok()
    .flatten()
    .map(|value| !value.eq_ignore_ascii_case("off"))
    .unwrap_or(false);
    set_parallel_range_enabled(enabled);
}

pub(super) fn parse_open_ended_range(value: Option<&str>) -> Option<u64> {
    let value = value?;
    let range = value.trim();
    let bytes = range.strip_prefix("bytes=")?;
    let (start, end) = bytes.split_once('-')?;
    if !end.trim().is_empty() {
        return None;
    }
    start.trim().parse::<u64>().ok()
}

pub(super) fn parse_single_byte_range(value: &str, total_size: u64) -> Option<(u64, u64)> {
    let range = value.trim();
    let bytes = range.strip_prefix("bytes=")?;
    if bytes.contains(',') {
        return None;
    }
    let (start, end) = bytes.split_once('-')?;
    let start = start.trim();
    let end = end.trim();
    if total_size == 0 {
        return None;
    }
    if start.is_empty() {
        let suffix_len = end.parse::<u64>().ok()?;
        if suffix_len == 0 {
            return None;
        }
        let range_start = total_size.saturating_sub(suffix_len);
        return Some((range_start, total_size - 1));
    }

    let range_start = start.parse::<u64>().ok()?;
    if range_start >= total_size {
        return None;
    }
    let range_end = if end.is_empty() {
        total_size - 1
    } else {
        end.parse::<u64>().ok()?.min(total_size - 1)
    };
    if range_end < range_start {
        return None;
    }
    Some((range_start, range_end))
}

pub(crate) fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim();
    let range = value.strip_prefix("bytes ")?;
    let (range, total) = range.split_once('/')?;
    if total == "*" {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    let total = total.trim().parse::<u64>().ok()?;
    (start <= end && end < total).then_some((start, end, total))
}

pub(super) fn is_parallel_range_excluded_url(remote_url: &str) -> bool {
    let Ok(url) = Url::parse(remote_url) else {
        return true;
    };
    let path = url.path().to_ascii_lowercase();
    path.ends_with(".m3u8")
}

pub(super) fn parallel_range_plan(
    remote_url: &str,
    request_range: Option<&str>,
    status: StatusCode,
    content_length: Option<u64>,
    content_range: Option<&str>,
    accept_ranges: &str,
    version: RangeVersion,
) -> Option<ParallelRangePlan> {
    if !accept_ranges
        .split(',')
        .any(|value| value.trim().eq_ignore_ascii_case("bytes"))
    {
        return None;
    }
    if is_parallel_range_excluded_url(remote_url) {
        return None;
    }

    let plan = if status == StatusCode::OK && request_range.is_none() {
        let content_length = content_length?;
        ParallelRangePlan {
            response_start: 0,
            response_end: content_length.checked_sub(1)?,
            total_size: content_length,
            content_length,
            version,
        }
    } else if status == StatusCode::PARTIAL_CONTENT {
        let requested_start = parse_open_ended_range(request_range)?;
        let (response_start, response_end, total_size) = parse_content_range(content_range?)?;
        let range_length = response_end - response_start + 1;
        if response_start != requested_start
            || content_length.is_some_and(|length| length != range_length)
        {
            return None;
        }
        ParallelRangePlan {
            response_start,
            response_end,
            total_size,
            content_length: range_length,
            version,
        }
    } else {
        return None;
    };

    if plan.content_length < PARALLEL_RANGE_MIN_BYTES {
        return None;
    }
    Some(plan)
}

pub(super) fn validate_range_response(
    status: StatusCode,
    headers: &HeaderMap,
    range: ByteRange,
    total_size: u64,
) -> Result<(), String> {
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(format!(
            "upstream returned {status} instead of 206 for bytes={}-{}",
            range.start, range.end,
        ));
    }
    let content_range = headers
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range);
    if content_range != Some((range.start, range.end, total_size)) {
        return Err(format!(
            "upstream Content-Range {content_range:?} does not match bytes {}-{}/{}",
            range.start, range.end, total_size,
        ));
    }
    if headers.get(CONTENT_LENGTH).is_some_and(|value| {
        value.to_str().ok().and_then(|value| value.parse::<u64>().ok()) != Some(range.len())
    }) {
        return Err("upstream range Content-Length does not match Content-Range".to_string());
    }
    if !is_identity_content_encoding(headers) {
        return Err("upstream returned an encoded range".to_string());
    }
    Ok(())
}
pub(crate) fn is_identity_content_encoding(headers: &HeaderMap) -> bool {
    headers.get(CONTENT_ENCODING).is_none_or(|value| {
        value.as_bytes().eq_ignore_ascii_case(b"identity")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_initial_and_changed_parallel_range_settings() {
        for enabled in [false, true] {
            let state = AtomicU8::new(UNINITIALIZED);
            assert!(update_parallel_range(&state, enabled));
            assert!(!update_parallel_range(&state, enabled));
            assert!(update_parallel_range(&state, !enabled));
            assert!(!update_parallel_range(&state, !enabled));
        }
    }

    #[test]
    fn range_parser_characterizes_single_range_semantics() {
        assert_eq!(parse_single_byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_single_byte_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_single_byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_single_byte_range("bytes=-200", 100), Some((0, 99)));
        assert_eq!(parse_single_byte_range("bytes=100-", 100), None);
        assert_eq!(parse_single_byte_range("bytes=9-8", 100), None);
        assert_eq!(parse_single_byte_range("bytes=0-1,3-4", 100), None);
    }

    #[test]
    fn range_headers_must_match_both_offsets_and_total_size() {
        let range = ByteRange { start: 10, end: 19 };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("10"));
        for value in ["bytes 9-18/100", "bytes 10-19/101", "bytes 10-18/100", "bytes 19-10/100", "bytes 10-19/19"] {
            headers.insert(CONTENT_RANGE, HeaderValue::from_static(value));
            assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, range, 100).is_err());
        }
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 10-19/100"));
        assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, range, 100).is_ok());
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("9"));
        assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, range, 100).is_err());
    }

    #[test]
    fn parallel_ranges_require_a_strong_etag_for_the_same_resolved_resource() {
        let url = Url::parse("https://example.test/video").unwrap();
        let mut headers = HeaderMap::new();
        assert!(RangeVersion::from_response(&url, &headers).is_none());
        for invalid in ["W/\"v1\"", "unquoted", "\"v1\", \"v2\""] {
            headers.insert(ETAG, HeaderValue::from_static(invalid));
            assert!(RangeVersion::from_response(&url, &headers).is_none());
        }
        headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
        let version = RangeVersion::from_response(&url, &headers).unwrap();
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &url, &headers).is_ok());
        assert!(version.validate(StatusCode::OK, &url, &headers).is_err());
        let other_url = url.join("other-video").unwrap();
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &other_url, &headers).is_err());
        let signed = url.join("?token=private").unwrap();
        assert_eq!(version.check(StatusCode::OK, &signed, &headers), Err(RangeVersionMismatch::ChangedUrl));
        headers.insert(ETAG, HeaderValue::from_static("\"v2\""));
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &url, &headers).is_err());
        assert_eq!(version.check(StatusCode::OK, &url, &headers), Err(RangeVersionMismatch::ChangedEtag));
        headers.insert(ETAG, HeaderValue::from_static("W/\"v1\""));
        assert_eq!(version.check(StatusCode::PARTIAL_CONTENT, &url, &headers), Err(RangeVersionMismatch::WeakEtag));
        headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
        headers.append(ETAG, HeaderValue::from_static("\"v1\""));
        assert_eq!(version.check(StatusCode::PARTIAL_CONTENT, &url, &headers), Err(RangeVersionMismatch::MultipleEtags));
        headers.remove(ETAG);
        assert!(version.validate(StatusCode::PARTIAL_CONTENT, &url, &headers).is_err());
        assert_eq!(version.check(StatusCode::PARTIAL_CONTENT, &url, &headers), Err(RangeVersionMismatch::MissingEtag));
    }
}
