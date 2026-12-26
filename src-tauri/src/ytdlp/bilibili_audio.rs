//! Alternate audio representations from one yt-dlp extraction. Keep the
//! original choice intact and let each reader handle its first real request.
use super::{cast_duration, format_has_audio, format_has_video, merge_headers, parse_headers, AudioFallback, CastDuration};
use crate::playback_source::bilibili;
use serde_json::Value;
use url::Url;

fn direct_url(format: &Value) -> Option<Url> {
    let mut url = Url::parse(format.get("url")?.as_str()?).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || format.get("protocol").and_then(Value::as_str).is_some_and(|p| !p.eq_ignore_ascii_case(url.scheme()))
        || cast_duration(format) == CastDuration::Live
        || format.get("fragments").is_some_and(|v| !v.is_null())
        || format.get("has_drm").and_then(Value::as_bool) == Some(true)
        || url.path().to_ascii_lowercase().contains(".m3u8")
        || format.get("ext").and_then(Value::as_str).is_some_and(|ext| ext.eq_ignore_ascii_case("m3u8"))
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

fn audio_track(format: &Value) -> Option<(Url, f64)> {
    if !format_has_audio(format) || format_has_video(format) {
        return None;
    }
    let url = direct_url(format)?;
    // Video may use a different CDN or port. Only the audio URLs are
    // candidates for a new request after a denied audio GET.
    if !bilibili::is_video_cdn(&url) {
        return None;
    }
    let rate = ["abr", "tbr"].into_iter().find_map(|key| {
        format.get(key)?.as_f64().filter(|rate| rate.is_finite() && *rate > 0.0)
    })?;
    Some((url, rate))
}

fn is_aac(format: &Value) -> bool {
    // An M4A container alone also admits codecs such as ALAC.
    let codec = format.get("acodec").and_then(Value::as_str).unwrap_or_default();
    is_aac_codec(codec)
}

pub(super) fn is_aac_codec(codec: &str) -> bool {
    matches!(codec.to_ascii_lowercase().as_str(), "aac" | "mp4a.40.2" | "mp4a.40.5" | "mp4a.40.29")
}

fn language(format: &Value) -> &str {
    format.get("language").and_then(Value::as_str).unwrap_or_default().trim()
}

fn headers(page: &str, common: &[(String, String)], format: &Value) -> Vec<(String, String)> {
    // yt-dlp may copy headers from a selected format into the top-level
    // result. Never copy its cookies or private referrer to another CDN.
    let mut headers = merge_headers(common, &parse_headers(format.get("http_headers")));
    headers.retain(|(name, value)| match name.to_ascii_lowercase().as_str() {
        "user-agent" | "accept" | "accept-language" | "sec-fetch-mode" | "sec-fetch-site" | "sec-fetch-dest" => true,
        "origin" => value == "https://www.bilibili.com",
        _ => false,
    });
    headers.push(("Referer".into(), page.to_owned()));
    headers
}

pub(super) fn fallbacks(raw_url: &str, item: &Value, primary: &Value) -> Vec<AudioFallback> {
    let Some(page) = bilibili::video_key(raw_url) else { return Vec::new(); };
    if cast_duration(item) == CastDuration::Live
        || item.get("_type").and_then(Value::as_str).is_some_and(|kind| kind != "video")
    {
        return Vec::new();
    }
    let Some(requested) = item.get("requested_formats").and_then(Value::as_array) else { return Vec::new(); };
    if requested.len() != 2 || !requested.iter().any(|format| {
        format_has_video(format) && !format_has_audio(format) && direct_url(format).is_some()
    }) {
        return Vec::new();
    }
    let Some((primary_url, primary_rate)) = audio_track(primary) else { return Vec::new(); };
    let mut options: Vec<_> = item.get("formats").and_then(Value::as_array).into_iter().flatten()
        .filter(|format| is_aac(format) && language(primary).eq_ignore_ascii_case(language(format)))
        .filter_map(|format| {
            let (url, rate) = audio_track(format)?;
            (rate < primary_rate).then_some((rate, url, format))
        })
        .collect();
    options.sort_by(|a, b| b.0.total_cmp(&a.0));

    let common = parse_headers(item.get("http_headers"));
    let mut ids = vec![primary.get("format_id")];
    let mut alternatives: Vec<AudioFallback> = Vec::new();
    for (_, url, format) in options {
        let id = format.get("format_id").filter(|id| !id.is_null());
        if url == primary_url || alternatives.iter().any(|candidate| candidate.url == url)
            || (id.is_some() && ids.contains(&id))
        {
            continue;
        }
        ids.push(id);
        alternatives.push(AudioFallback {
            url,
            headers: headers(&page, &common, format),
            available_at: format.get("available_at").and_then(Value::as_i64),
            expires_at: format.get("expires_at").and_then(Value::as_i64),
        });
        if alternatives.len() == 2 { break; }
    }
    alternatives
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ytdlp::{
        cache_cast_resolution, cached_cast_resolution, select_cast_streams, select_local_streams,
        CastResolutionContext, ResolvedCastStreams, YtdlpFormatSettings, YtdlpSettings,
    };
    use serde_json::json;

    const PAGE: &str = "https://www.bilibili.com/video/BV1PY411e7J6?p=4";

    fn extraction() -> Value {
        let video = json!({
            "format_id": "30080", "url": "https://video.mcdn.bilivideo.cn:4483/part4/30080.m4s",
            "protocol": "https", "vcodec": "avc1.640032", "acodec": "none", "height": 960
        });
        let audio = json!({
            "format_id": "30280", "url": "https://audio.bilivideo.com/part4/30280.m4s",
            "protocol": "https", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2",
            "abr": 85.804, "http_headers": { "Cookie": "main-only", "User-Agent": "main" }
        });
        json!({
            "live_status": "not_live",
            "http_headers": {
                "Authorization": "private", "Cookie": "private", "User-Agent": "default",
                "Referer": "https://www.bilibili.com/video/BV1PY411e7J6?p=4&token=private"
            },
            "requested_formats": [video, audio],
            "formats": [
                audio,
                {
                    "format_id": "30216", "url": "https://low.bilivideo.com/part4/30216.m4s",
                    "protocol": "https", "ext": "m4a", "vcodec": "none",
                    "acodec": "mp4a.40.5", "abr": 32.979
                },
                {
                    "format_id": "30232", "url": "https://mid.bilivideo.com/part4/30232.m4s",
                    "protocol": "https", "ext": "m4a", "vcodec": "none",
                    "acodec": "mp4a.40.2", "abr": 72.355, "available_at": 1_789_000_005,
                    "http_headers": { "user-agent": "middle" }
                },
                video
            ]
        })
    }

    fn check_alternatives(items: &[AudioFallback]) {
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].url.path(), "/part4/30232.m4s");
        assert_eq!(items[1].url.path(), "/part4/30216.m4s");
        assert_eq!(items[0].available_at, Some(1_789_000_005));
        assert_eq!(items[1].available_at, None);
        for (track, agent) in items.iter().zip(["middle", "default"]) {
            assert_eq!(track.headers.len(), 2);
            assert!(track.headers.iter().any(|(name, value)| name.eq_ignore_ascii_case("User-Agent") && value == agent));
            assert!(track.headers.iter().any(|(name, value)| name == "Referer" && value == PAGE));
        }
    }

    #[test]
    fn local_and_cached_cast_audio_use_only_the_selected_parts_alternatives() {
        let value = extraction();
        let streams = select_local_streams(PAGE, &value);
        assert_eq!(streams.len(), 2);
        assert!(streams[0].audio_fallbacks.is_empty());
        assert!(streams[1].url.ends_with("30280.m4s"));
        check_alternatives(&streams[1].audio_fallbacks);

        let settings = YtdlpSettings::new(Some("bili-audio-test".into()), None, YtdlpFormatSettings::default());
        let context = CastResolutionContext::new(&settings, None);
        let cast = select_cast_streams(PAGE, &value, &settings.format).unwrap();
        cache_cast_resolution(PAGE, &context, cast);
        assert!(cached_cast_resolution("https://www.bilibili.com/video/BV1PY411e7J6?p=3", &context).is_none());
        let Some(ResolvedCastStreams::VideoAudio { audio_url, audio_fallbacks, .. }) =
            cached_cast_resolution(PAGE, &context) else { panic!("expected separate audio"); };
        assert!(audio_url.ends_with("30280.m4s"));
        check_alternatives(&audio_fallbacks);
    }

    #[test]
    fn each_reader_uses_the_rate_of_its_actual_primary_audio() {
        let mut value = extraction();
        // mpv uses the requested audio. The cast selector independently prefers the highest AAC.
        value["requested_formats"] = json!([value["formats"][2], value["formats"][3]]);
        let streams = select_local_streams(PAGE, &value);
        assert!(streams[0].url.ends_with("30232.m4s"));
        assert_eq!(streams[0].audio_fallbacks.len(), 1);
        assert_eq!(streams[0].audio_fallbacks[0].url.path(), "/part4/30216.m4s");
        assert!(streams[1].audio_fallbacks.is_empty());
        let Some(ResolvedCastStreams::VideoAudio { audio_fallbacks, .. }) =
            select_cast_streams(PAGE, &value, &YtdlpFormatSettings::default()) else { panic!("expected separate audio"); };
        check_alternatives(&audio_fallbacks);
    }

    #[test]
    fn at_most_two_compatible_tracks_are_selected_by_rate_not_format_order() {
        let mut item = extraction();
        let mut extra = item["formats"][1].clone();
        extra["format_id"] = json!("alternate");
        extra["url"] = json!("https://alt.bilivideo.com/part4/alternate.m4s");
        extra["abr"] = json!(null);
        extra["tbr"] = json!(52.5);
        item["formats"].as_array_mut().unwrap().push(extra);
        let streams = select_local_streams(PAGE, &item);
        let selected: Vec<_> = streams[1].audio_fallbacks.iter().map(|item| item.url.path()).collect();
        assert_eq!(selected, ["/part4/30232.m4s", "/part4/alternate.m4s"]);
    }

    #[test]
    fn never_offer_alternatives_for_other_sites_live_or_non_split_inputs() {
        let value = extraction();
        for page in [
            "https://www.youtube.com/watch?v=example",
            "https://space.bilibili.com/42/lists/1?type=season",
            "https://b23.tv/short",
        ] {
            assert!(select_local_streams(page, &value).iter().all(|stream| stream.audio_fallbacks.is_empty()));
            assert!(matches!(select_cast_streams(page, &value, &YtdlpFormatSettings::default()),
                Some(ResolvedCastStreams::VideoAudio { audio_fallbacks, .. }) if audio_fallbacks.is_empty()));
        }
        for (field, invalid) in [
            ("is_live", json!(true)), ("live_status", json!("is_upcoming")), ("_type", json!("playlist")),
            ("requested_formats", json!([value["formats"][0]])),
        ] {
            let mut item = value.clone();
            item[field] = invalid;
            assert!(select_local_streams(PAGE, &item).iter().all(|stream| stream.audio_fallbacks.is_empty()));
        }
        for (field, invalid) in [
            ("url", json!("https://unrelated.example/audio")), ("protocol", json!("m3u8_native")),
            ("abr", json!(null)), ("vcodec", json!("avc1")),
        ] {
            let mut item = value.clone();
            item["requested_formats"][1][field] = invalid;
            assert!(select_local_streams(PAGE, &item)[1].audio_fallbacks.is_empty());
        }
    }

    #[test]
    fn rejects_wrong_languages_codecs_origins_and_duplicate_or_higher_tracks() {
        let mut item = extraction();
        item["requested_formats"][1]["language"] = json!("zh-Hans");
        let mut audio = item["formats"][2].clone();
        audio["language"] = json!("zh-hans");
        let primary = item["requested_formats"][1].clone();
        for (field, invalid) in [
            ("language", json!("en")), ("language", json!(null)), ("acodec", json!("alac")),
            ("vcodec", json!("avc1")), ("protocol", json!("m3u8_native")), ("abr", json!(85.804)),
            ("abr", json!(160)), ("abr", json!(0)), ("has_drm", json!(true)),
            ("url", json!("https://audio.bilivideo.com/index.m3u8")),
            ("url", json!("https://audio.bilivideo.com.invalid/track.m4s")),
            ("url", json!("https://username:password@audio.bilivideo.com/track.m4s")),
            ("url", json!("http://audio.bilivideo.com/track.m4s")),
            ("url", primary["url"].clone()), ("format_id", primary["format_id"].clone()),
        ] {
            let mut candidate = audio.clone();
            candidate[field] = invalid;
            item["formats"] = json!([candidate]);
            assert!(fallbacks(PAGE, &item, &primary).is_empty(), "{field}");
        }
        let mut duplicate_id = audio.clone();
        duplicate_id["url"] = json!("https://mirror.bilivideo.com/part4/30232.m4s");
        let mut duplicate_url = audio.clone();
        duplicate_url["format_id"] = json!("other");
        item["formats"] = json!([audio, duplicate_id, duplicate_url]);
        assert_eq!(fallbacks(PAGE, &item, &primary).len(), 1);
    }
}
