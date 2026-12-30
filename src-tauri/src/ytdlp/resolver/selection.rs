//! A v1 format is one track or manifest. Select a complete combination before
//! handing it to the existing mpv and cast adapters.
use super::{cache, client, track::{Attempt, Source, Track}, Server};
use crate::ytdlp::storyboard::Storyboard;
use super::super::{AudioFallback, CastDuration, ResolvedCastStreams, ResolvedMedia,
    ResolvedStream, YoutubePage, YtdlpFormatSettings, YtdlpVideoCodec};
use crate::playback_source::bilibili;
use serde::Deserialize;
use std::{cmp::Reverse, collections::HashMap, sync::Arc};
use url::Url;

const NONE: &str = "resolver:format_unavailable";

#[derive(Deserialize)]
pub(super) struct Media {
    title: Option<String>,
    duration: Option<f64>,
    is_live: bool,
    #[serde(default)]
    formats: Vec<Format>,
    #[serde(default)]
    streams: Vec<Format>,
    #[serde(default)]
    alternatives: Option<Vec<Format>>,
}

#[derive(Deserialize)]
pub(super) struct Format {
    id: String,
    #[serde(rename = "type")]
    pub(super) kind: String,
    protocol: String,
    pub(super) url: String,
    headers: HashMap<String, String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    #[serde(default, deserialize_with = "diagnostic_width")]
    width: Option<u32>,
    height: Option<u32>,
    language: Option<String>,
    bitrate_kbps: Option<f64>,
    audio_bitrate_kbps: Option<f64>,
    available_at: Option<f64>,
    pub(super) expires_at: Option<i64>,
    format_id: Option<String>,
}

// Width only appears in logs. An unexpected value must not discard the whole response.
fn diagnostic_width<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<u32>, D::Error> {
    let value = serde_json::Value::deserialize(de)?;
    Ok(match value {
        serde_json::Value::Number(n) => n.as_u64().and_then(|v| v.try_into().ok()),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    })
}

impl Format {
    fn is_aac(&self) -> bool {
        self.audio_codec.as_deref().is_some_and(super::super::bilibili_audio::is_aac_codec)
    }

    fn rate(&self) -> u64 {
        let rate = self.audio_bitrate_kbps.filter(|v| *v > 0.0).or(self.bitrate_kbps).unwrap_or_default();
        (rate * 1000.0) as u64
    }

    fn video(&self) -> &str {
        self.video_codec.as_deref().unwrap_or("")
    }

    fn available_at(&self) -> Option<i64> {
        self.available_at.filter(|t| *t > 0.0).map(|t| t.ceil() as i64)
    }

    fn headers(&self) -> Vec<(String,String)> {
        self.headers.iter().filter(|(k,v)| {
            matches!(k.to_ascii_lowercase().as_str(), "user-agent" | "referer" | "origin" | "accept" | "accept-language")
                && v.len() <= 4096 && !v.chars().any(char::is_control)
        }).map(|(k,v)| (k.clone(), v.clone())).collect()
    }

    pub(super) fn diagnostics(&self) -> String {
        fn label(value: Option<&str>) -> &str {
            value.filter(|s| !s.is_empty() && s.len() <= 48
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))).unwrap_or("-")
        }
        format!("format_id={} protocol={} video_codec={} audio_codec={} width={} height={} bitrate_kbps={} audio_bitrate_kbps={}",
            label(self.format_id.as_deref()), label(Some(&self.protocol)),
            label(self.video_codec.as_deref()), label(self.audio_codec.as_deref()),
            self.width.unwrap_or_default(), self.height.unwrap_or_default(),
            self.bitrate_kbps.unwrap_or_default(), self.audio_bitrate_kbps.unwrap_or_default())
    }

    fn stream(&self, attempt: &Arc<Attempt>, audio_fallbacks: Vec<AudioFallback>) -> ResolvedStream {
        let track = Track::new(attempt.clone(), self, &audio_fallbacks);
        ResolvedStream {
            url: self.url.clone(), headers: self.headers(), available_at: self.available_at(),
            audio_fallbacks, resolver_track: Some(Arc::new(track)),
        }
    }

    fn direct(&self) -> bool {
        self.protocol == "http" && Url::parse(&self.url).is_ok_and(|u| !u.path().to_ascii_lowercase().ends_with(".m3u8"))
    }

    fn valid(&self, hosts: &std::collections::HashSet<String>) -> bool {
        matches!(self.kind.as_str(), "combined" | "audio" | "video" | "manifest")
            && matches!(self.protocol.as_str(), "http" | "hls")
            && (self.kind != "manifest" || self.protocol == "hls")
            && self.expires_at.is_none_or(|t| t > chrono::Utc::now().timestamp())
            && client::public_host(&self.url).is_some_and(|h| hosts.contains(&h))
    }
}

struct Choice<'a> {
    primary: &'a Format,
    audio: Option<&'a Format>,
}

impl Media {
    pub(super) fn is_extract(&self) -> bool {
        !self.formats.is_empty()
    }

    pub(super) fn cache_lifetime(&self) -> Option<std::time::Duration> {
        // The selected pair returned by /resolve depends on preferences. Never cache it here.
        if self.formats.is_empty() { return None; }
        let max_age = if self.is_live { 15 } else { 180 };
        let seconds = self.formats.iter().filter_map(|f| f.expires_at).min()
            .map(|expires| expires - chrono::Utc::now().timestamp() - 30)
            .unwrap_or(max_age).clamp(0, max_age);
        (seconds > 0).then(|| std::time::Duration::from_secs(seconds as u64))
    }

    pub(super) async fn validate(&mut self) -> Result<(), String> {
        let all = self.formats.iter().chain(&self.streams).chain(self.alternatives.iter().flatten());
        let mut ids = std::collections::HashSet::new();
        if (self.is_extract() && !self.streams.is_empty())
            || all.clone().any(|f| f.id.is_empty() || !ids.insert(&f.id)) {
            return Err("resolver:invalid_response".into());
        }
        let hosts = client::public_hosts(all.map(|f| f.url.as_str())).await;
        let has_sound = self.formats.iter().any(|f| matches!(f.kind.as_str(), "audio" | "combined"));
        let has_video = self.formats.iter().any(|f| matches!(f.kind.as_str(), "video" | "combined" | "manifest"));
        self.formats.retain(|f| f.valid(&hosts));
        if let Some(alternatives) = &mut self.alternatives {
            alternatives.retain(|f| f.valid(&hosts));
        }
        // Only a usable response may clear a prior rejection in the cache.
        if !self.is_extract() { self.resolved_choice()?; }
        if self.streams.iter().any(|f| !f.valid(&hosts))
            || (has_sound && self.formats.iter().all(|f| f.kind == "video"))
            || (has_video && self.formats.iter().all(|f| f.kind == "audio")) {
            return Err(NONE.into());
        }
        Ok(())
    }

    // A resolve-only server already chose the pair. Never mix in alternatives.
    fn resolved_choice(&self) -> Result<Choice<'_>, String> {
        match self.streams.as_slice() {
            [one] => Ok(Choice { primary: one, audio: None }),
            [v,a] if v.kind == "video" && a.kind == "audio" => Ok(Choice { primary: v, audio: Some(a) }),
            _ => Err(NONE.into()),
        }
    }

    fn select(&self, prefs: &YtdlpFormatSettings, cast: bool) -> Result<Choice<'_>, String> {
        if !self.is_extract() { return self.resolved_choice(); }
        let audio = self.formats.iter().filter(|f| f.kind == "audio")
            .max_by_key(|f| (cast && f.is_aac(), f.rate(), f.direct()));
        if self.formats.iter().all(|f| f.kind == "audio") {
            return Ok(Choice { primary: audio.ok_or(NONE)?, audio: None });
        }
        let silent = self.formats.iter().all(|f| f.kind == "video");
        self.formats.iter().filter_map(|f| match f.kind.as_str() {
            "combined" | "manifest" => Some(Choice { primary: f, audio: None }),
            "video" if audio.is_some() || silent => Some(Choice { primary: f, audio }),
            _ => None,
        }).max_by_key(|pair| {
            let f = pair.primary;
            let h = if f.kind == "manifest" { 0 } else { f.height.unwrap_or(0) };
            let group = if h == 0 { 1 } else if h <= prefs.max_height { 2 } else { 0 };
            let rank = [YtdlpVideoCodec::H264, YtdlpVideoCodec::Vp9, YtdlpVideoCodec::Av1, YtdlpVideoCodec::H265]
                .iter().position(|codec| codec.matches(f.video())).unwrap_or(4);
            let combined = f.kind == "combined";
            (group, Reverse(h.saturating_sub(prefs.max_height)), prefs.video_codec.matches(f.video()),
                h == prefs.max_height, if cast { h } else { 0 }, cast && combined,
                Reverse(rank), h, f.direct(), combined, f.rate())
        }).ok_or_else(|| NONE.into())
    }

    fn backups(&self, page: &str, video: &Format, main: &Format) -> Vec<AudioFallback> {
        if self.is_live || bilibili::video_key(page).is_none() || !video.direct() || !main.direct()
            || !Url::parse(&main.url).is_ok_and(|url| bilibili::is_video_cdn(&url)) {
            return Vec::new();
        }
        let mut choices = self.formats.iter().chain(self.alternatives.iter().flatten())
            .filter(|f| f.kind == "audio" && f.direct() && f.is_aac()
                && f.language.as_deref().unwrap_or("").trim().eq_ignore_ascii_case(main.language.as_deref().unwrap_or("").trim())
                && f.rate() > 0 && f.rate() < main.rate())
            .collect::<Vec<_>>();
        choices.sort_by_key(|f| Reverse(f.rate()));
        let mut ids = std::collections::HashSet::new();
        if let Some(id) = &main.format_id { ids.insert(id); }
        let mut used = std::collections::HashSet::from([main.url.split('#').next().unwrap_or("").to_string()]);
        choices.into_iter().filter_map(|f| {
            let mut url = Url::parse(&f.url).ok()?;
            url.set_fragment(None);
            if !bilibili::is_video_cdn(&url) || !used.insert(url.to_string())
                || f.format_id.as_ref().is_some_and(|id| !ids.insert(id)) { return None; }
            Some(AudioFallback { url, headers: f.headers(), available_at: f.available_at(), expires_at: f.expires_at })
        }).take(2).collect()
    }

    fn cast(&self, url: &str, prefs: &YtdlpFormatSettings) -> Result<ResolvedCastStreams, String> {
        let Choice { primary, audio } = self.select(prefs, true)?;
        let Some(audio) = audio else {
            return Ok(ResolvedCastStreams::Single {
                url: primary.url.clone(), headers: primary.headers(),
                available_at: primary.available_at(), public_only: true,
            });
        };
        let duration = if self.is_live { CastDuration::Live } else {
            self.duration.filter(|d| *d > 0.0).map(CastDuration::Vod).unwrap_or(CastDuration::Unknown)
        };
        Ok(ResolvedCastStreams::VideoAudio {
            public_only: true,
            duration, video_url: primary.url.clone(), audio_url: audio.url.clone(),
            audio_fallbacks: self.backups(url, primary, audio),
            video_headers: primary.headers(), audio_headers: audio.headers(),
            video_available_at: primary.available_at(), audio_available_at: audio.available_at(),
        })
    }
}

// Only a media rejection can arm this one-shot retry. API failures never get a ticket.
pub(crate) struct Retry {
    attempt: Arc<Attempt>,
    // Moved into the local playback session at commit. Gateway tracks retain
    // the shared Attempt beyond playback, so it must not own preview URLs.
    pub(crate) storyboard: Option<Arc<Storyboard>>,
    prefs: YtdlpFormatSettings,
    pub(crate) live: bool,
}

impl Retry {
    pub(in crate::ytdlp) fn local_youtube(
        page: &str, streams: &mut [ResolvedStream], prefs: YtdlpFormatSettings, live: bool, retried: bool,
        media: &serde_json::Value,
    ) -> Option<Self> {
        if live { return None; }
        let Some(YoutubePage::Video(id)) = YoutubePage::parse(page) else { return None; };
        let storyboard = Storyboard::from_youtube(&id, media).map(Arc::new);
        let attempt = Arc::new(Attempt::local_youtube(page, retried));
        let track = Arc::new(Track::local_youtube(attempt.clone()));
        for stream in streams {
            stream.resolver_track = Some(track.clone());
        }
        Some(Self { attempt, storyboard, prefs, live })
    }

    pub(crate) fn is_remote(&self) -> bool { matches!(self.attempt.source, Source::Remote { .. }) }

    // mpv may drain a single track without reporting a file error. Watch the
    // shared gateway result for the lifetime of this YouTube VOD entry only.
    pub(crate) fn youtube_attempt(&self) -> Option<Arc<Attempt>> {
        if self.live { return None; }
        if let Source::Remote { origin, .. } = &self.attempt.source {
            if !matches!(YoutubePage::parse(&origin.key.page), Some(YoutubePage::Video(_))) {
                return None;
            }
        }
        Some(self.attempt.clone())
    }

    pub(crate) fn was_denied(&self) -> bool { self.attempt.denial_status().is_some() }

    pub(crate) fn retried(&self) -> bool { self.attempt.retried }

    pub(crate) fn denial_message(&self) -> &'static str {
        if self.is_remote() {
            "Media resolved, but playback was denied. Check the player and YtResolver network routes."
        } else {
            "YouTube denied access to the refreshed stream. Try reopening the video."
        }
    }

    pub(crate) async fn refresh(self, app: &tauri::AppHandle) -> Result<ResolvedMedia, String> {
        let mut settings = super::super::settings::resolve(app);
        let active = super::active(app, settings.binary.path.is_some())?;
        match &self.attempt.source {
            Source::LocalYoutube(page) if active.is_none() => {
                settings.format = self.prefs;
                super::super::extract_media(app, page, settings, true).await
            }
            Source::Remote { origin, .. } if active.as_ref() == Some(&origin.key.server) => {
                let key = &origin.key;
                if !client::public_page(&key.page).await { return Err("resolver:target_forbidden".into()); }
                resolve_local(&key.server, &key.page, &self.prefs, true).await
            }
            _ => Err("resolver:identity".into()),
        }
    }
}

pub(super) async fn resolve_local(
    server: &Server, page: &str, prefs: &YtdlpFormatSettings, retried: bool,
) -> Result<ResolvedMedia, String> {
    let batch = cache::extract(server, page, prefs, false, retried).await?;
    let media = &batch.media;
    let Choice { primary, audio } = media.select(prefs, false)?;
    // Bypassing a prior denial on a new open does not spend this playback's retry.
    let attempt = Arc::new(Attempt::new(&batch, retried));
    let mut streams = vec![primary.stream(&attempt, Vec::new())];
    if let Some(audio) = audio {
        streams.push(audio.stream(&attempt, media.backups(page, primary, audio)));
    }
    Ok(ResolvedMedia {
        streams, title: media.title.clone(), is_live_playback: media.is_live,
        retry: Some(Retry { attempt, storyboard: None, prefs: prefs.clone(), live: media.is_live }),
    })
}

pub(crate) async fn resolve_media(server: Server, url: &str, prefs: &YtdlpFormatSettings) -> Result<ResolvedMedia, String> {
    let page = bilibili::video_key(url).unwrap_or_else(|| url.to_string());
    resolve_local(&server, &page, prefs, false).await
}

pub(crate) async fn resolve_cast(server: Server, url: &str, prefs: &YtdlpFormatSettings) -> Result<ResolvedCastStreams, String> {
    let page = bilibili::video_key(url).unwrap_or_else(|| url.to_string());
    cache::extract(&server, &page, prefs, true, false).await?.media.cast(&page, prefs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn combined_track_logs_total_and_audio_bitrates_separately() {
        let format: Format = serde_json::from_value(json!({
            "id":"av", "type":"combined", "protocol":"http", "url":"https://1.1.1.1/movie",
            "headers":{}, "format_id":"251-drc", "bitrate_kbps":2500, "audio_bitrate_kbps":128
        })).unwrap();
        let description = format.diagnostics();
        assert!(description.contains("format_id=251-drc"));
        assert!(description.contains("bitrate_kbps=2500 audio_bitrate_kbps=128"));
    }

    #[test]
    fn track_diagnostics_exclude_headers_urls_and_control_characters() {
        let format: Format = serde_json::from_value(json!({
            "id":"v", "type":"video", "protocol":"http", "url":"https://1.1.1.1/private",
            "headers":{"Referer":"private"}, "format_id":"a?token=private", "video_codec":"avc1.640028",
            "audio_codec":"unsafe\nprivate", "width":"1920", "height":1080, "bitrate_kbps":1280
        })).unwrap();
        let description = format.diagnostics();
        assert!(description.contains("format_id=- protocol=http video_codec=avc1.640028 audio_codec=-"));
        assert!(description.contains("width=1920 height=1080 bitrate_kbps=1280"));
        assert!(!description.contains("private"));
    }

    #[test]
    fn bilibili_backups_keep_the_part_headers_language_and_actual_codec() {
        let page = "https://www.bilibili.com/video/BV1ms411Q7vw?p=4";
        let audio = |id: &str, rate: u32, language: &str, codec: &str| json!({
            "id":id, "type":"audio", "protocol":"http", "url":format!("https://audio.bilivideo.com/{id}"),
            "headers":{"Referer":page,"User-Agent":id}, "audio_codec":codec, "language":language,
            "audio_bitrate_kbps":rate, "bitrate_kbps":999, "available_at":123.5
        });
        let mut media: Media = serde_json::from_value(json!({"is_live":false,"formats":[
            {"id":"v","type":"video","protocol":"http","url":"https://v.bilivideo.com/v","headers":{},"height":720},
            audio("original",192,"zh","mp4a.40.2"), audio("other",180,"en","aac"),
            audio("lossless",170,"zh","alac"), audio("low",64,"zh","aac"),
            audio("copy",130,"zh","aac"), audio("medium",128,"ZH","aac"),
            audio("high",160,"zh","mp4a.40.2")
        ]})).unwrap();
        media.formats[5].format_id = Some("same".into());
        media.formats[7].format_id = Some("same".into());
        media.formats[7].expires_at = Some(1_900_000_000);
        let selected_backups = |media: &Media| {
            let Choice { primary, audio } = media.select(&Default::default(), false).unwrap();
            media.backups(page, primary, audio.unwrap())
        };
        let backups = selected_backups(&media);
        assert_eq!(backups.iter().map(|a| a.url.path()).collect::<Vec<_>>(), ["/high", "/medium"]);
        assert_eq!(backups[0].available_at, Some(124));
        assert_eq!(backups[0].expires_at, Some(1_900_000_000));
        assert_eq!(backups[1].expires_at, None);
        assert!(backups[0].headers.contains(&("Referer".into(), page.into())));
        assert!(backups[0].headers.contains(&("User-Agent".into(), "high".into())));
        media.is_live = true;
        assert!(selected_backups(&media).is_empty());
    }
}
