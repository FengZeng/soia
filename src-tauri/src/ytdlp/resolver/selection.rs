//! A v1 format is one track or manifest. Select a complete combination before
//! handing it to the existing mpv and cast adapters.
use super::{cache, client, Server};
use super::super::{AudioFallback, CastDuration, ResolvedCastStreams, ResolvedMedia,
    ResolvedStream, YtdlpFormatSettings, YtdlpVideoCodec};
use crate::playback_source::bilibili;
use serde::Deserialize;
use std::{cmp::Reverse, collections::HashMap, sync::{Arc, atomic::{AtomicBool, Ordering}}};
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
struct Format {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    protocol: String,
    url: String,
    headers: HashMap<String, String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    height: Option<u32>,
    language: Option<String>,
    bitrate_kbps: Option<f64>,
    audio_bitrate_kbps: Option<f64>,
    available_at: Option<f64>,
    expires_at: Option<i64>,
    format_id: Option<String>,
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
        !self.formats.is_empty() && self.streams.is_empty()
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
        let mut ids = std::collections::HashSet::new();
        if self.formats.iter().chain(&self.streams).chain(self.alternatives.iter().flatten())
            .any(|f| f.id.is_empty() || !ids.insert(&f.id)) {
            return Err("resolver:invalid_response".into());
        }
        let hosts = client::public_hosts(self.formats.iter().chain(&self.streams).chain(self.alternatives.iter().flatten())
            .map(|f| f.url.as_str())).await;
        let has_sound = self.formats.iter().any(|f| matches!(f.kind.as_str(), "audio" | "combined"));
        let has_video = self.formats.iter().any(|f| matches!(f.kind.as_str(), "video" | "combined" | "manifest"));
        self.formats.retain(|f| f.valid(&hosts));
        if let Some(alternatives) = &mut self.alternatives {
            alternatives.retain(|f| f.valid(&hosts));
        }
        if self.streams.iter().any(|f| !f.valid(&hosts))
            || (has_sound && self.formats.iter().all(|f| f.kind == "video"))
            || (has_video && self.formats.iter().all(|f| f.kind == "audio")) {
            return Err(NONE.into());
        }
        Ok(())
    }

    fn select(&self, prefs: &YtdlpFormatSettings, cast: bool) -> Result<Choice<'_>, String> {
        if self.formats.is_empty() {
            // A resolve-only server already chose the pair; never mix in alternatives.
            return match self.streams.as_slice() {
                [one] => Ok(Choice { primary: one, audio: None }),
                [v,a] if v.kind == "video" && a.kind == "audio" => Ok(Choice { primary: v, audio: Some(a) }),
                _ => Err(NONE.into()),
            };
        }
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
            Some(AudioFallback { url, headers: f.headers(), available_at: f.available_at() })
        }).take(2).collect()
    }

    fn local(&self, url: &str, prefs: &YtdlpFormatSettings) -> Result<ResolvedMedia, String> {
        let Choice { primary, audio } = self.select(prefs, false)?;
        let mut streams = vec![ResolvedStream {
            url: primary.url.clone(), headers: primary.headers(), available_at: primary.available_at(),
            audio_fallbacks: Vec::new(),
        }];
        if let Some(a) = audio {
            streams.push(ResolvedStream {
                url: a.url.clone(), headers: a.headers(), available_at: a.available_at(),
                audio_fallbacks: self.backups(url, primary, a),
            });
        }
        Ok(ResolvedMedia { streams, title: self.title.clone(), is_live_playback: self.is_live, retry: None })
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
    pub(crate) denied: Arc<AtomicBool>,
    server: Server,
    prefs: YtdlpFormatSettings,
    page: String,
    pub(crate) live: bool,
    pub(crate) refreshed: bool,
}

impl Retry {
    pub(crate) fn needed(&self) -> bool { self.denied.load(Ordering::Acquire) }

    pub(crate) async fn refresh(self, app: &tauri::AppHandle) -> Result<ResolvedMedia, String> {
        let settings = super::super::settings::resolve(app);
        if super::active(app, settings.binary.path.is_some())?.as_ref() != Some(&self.server) {
            return Err("resolver:identity".into());
        }
        if !client::public_page(&self.page).await { return Err("resolver:target_forbidden".into()); }
        let media = cache::extract(&self.server, &self.page, &self.prefs, false, true).await?;
        let mut result = media.local(&self.page, &self.prefs)?;
        result.retry = Some(Self { denied: Arc::default(), refreshed: true, ..self });
        Ok(result)
    }
}

pub(crate) async fn resolve_media(server: Server, url: &str, prefs: &YtdlpFormatSettings) -> Result<ResolvedMedia, String> {
    let page = bilibili::video_key(url).unwrap_or_else(|| url.to_string());
    let data = cache::extract(&server, &page, prefs, false, false).await?;
    let mut media = data.local(&page, prefs)?;
    media.retry = Some(Retry { denied: Arc::default(), server, prefs: prefs.clone(), page, live: data.is_live, refreshed: false });
    Ok(media)
}

pub(crate) async fn resolve_cast(server: Server, url: &str, prefs: &YtdlpFormatSettings) -> Result<ResolvedCastStreams, String> {
    let page = bilibili::video_key(url).unwrap_or_else(|| url.to_string());
    cache::extract(&server, &page, prefs, true, false).await?.cast(&page, prefs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        let tracks = media.local(page, &Default::default()).unwrap();
        let backups = &tracks.streams[1].audio_fallbacks;
        assert_eq!(backups.iter().map(|a| a.url.path()).collect::<Vec<_>>(), ["/high", "/medium"]);
        assert_eq!(backups[0].available_at, Some(124));
        assert!(backups[0].headers.contains(&("Referer".into(), page.into())));
        assert!(backups[0].headers.contains(&("User-Agent".into(), "high".into())));
        media.is_live = true;
        assert!(media.local(page, &Default::default()).unwrap().streams[1].audio_fallbacks.is_empty());
    }
}
