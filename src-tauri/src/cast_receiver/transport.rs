use super::{Network, relay::{self, Relay}, soap::{self, Action, Call, Fault, Reply}};
use crate::protocol::{PlaybackCommandDto as Command, PlaybackSnapshotDto};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use url::Url;

const SINK: &str = "http-get:*:video/mp4:*,http-get:*:video/x-flv:*,http-get:*:video/flv:*,http-get:*:audio/mp4:*,http-get:*:audio/mpeg:*,http-get:*:audio/aac:*,http-get:*:audio/flac:*,http-get:*:audio/wav:*,http-get:*:audio/ogg:*,http-get:*:video/mp2t:*,http-get:*:application/vnd.apple.mpegurl:*,http-get:*:application/x-mpegurl:*";
const WAIT_FOR_PLAY: Duration = Duration::from_secs(30);
const RETAIN_RESULT: Duration = Duration::from_secs(60);
const STALL_LIMIT: Duration = Duration::from_secs(30);
const NOT_IMPLEMENTED: &str = "NOT_IMPLEMENTED";
const POLL_LOG_INTERVAL: Duration = Duration::from_secs(30);
const POLL_LOG_TAIL_SECS: f64 = 10.0;
pub(super) const NEXT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Media {
    pub original: String,
    pub url: Url,
    pub title: String,
    pub mime: String,
    duration: Option<f64>,
    metadata: String,
}

pub(super) fn parse_time(text: &str) -> Result<f64, Fault> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, sub)) if !sub.is_empty() && sub.len() <= 9 && sub.bytes().all(|b| b.is_ascii_digit()) =>
            (whole, sub.parse::<u32>().map_err(|_| 711u16)? as f64 / 10f64.powi(sub.len() as i32)),
        Some(_) => return Err(711),
        None => (text, 0.0),
    };
    let mut fields = whole.split(':');
    let mut number = |hour: bool| {
        let value = fields.next().ok_or(711u16)?;
        if (!hour && value.len() != 2) || value.len() > 6 || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(711);
        }
        value.parse::<u32>().map_err(|_| 711u16)
    };
    let (hours, minutes, seconds) = (number(true)?, number(false)?, number(false)?);
    if fields.next().is_some() || minutes >= 60 || seconds >= 60 { return Err(711); }
    Ok((hours * 3600 + minutes * 60 + seconds) as f64 + fraction)
}

fn time(seconds: f64) -> String {
    let n = seconds.max(0.0) as u64;
    format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60)
}

impl Media {
    pub fn parse(call: &Call) -> Result<Self, Fault> {
        let original = call.args["CurrentURI"].clone();
        let url = relay::parse_uri(&original)?;
        let metadata = call.args.get("CurrentURIMetaData").cloned().unwrap_or_default();
        let mut title = "DLNA".to_owned();
        let mut mime = String::new();
        let mut duration = None;
        if !metadata.is_empty() && metadata != NOT_IMPLEMENTED {
            let doc = soap::document(&metadata)?;
            if !doc.root_element().has_tag_name("DIDL-Lite") { return Err(402); }
            if let Some(value) = doc.descendants().find(|n| n.has_tag_name("title")).and_then(|n| n.text()) {
                let value = value.trim();
                if !value.is_empty() && !value.contains("://") && !value.contains('?')
                    && !value.contains("${") && !value.chars().any(char::is_control) {
                    title = value.chars().take(180).collect();
                }
            }
            let mut resources = doc.descendants().filter(|n| n.has_tag_name("res"));
            let matched = resources.clone().find(|n| n.text().map(str::trim) == Some(original.as_str()));
            if let Some(resource) = matched.or_else(|| resources.next()) {
                duration = resource.attribute("duration").and_then(|s| parse_time(s).ok()).filter(|v| *v > 0.0);
                if let Some(value) = resource.attribute("protocolInfo").and_then(|s| s.split(':').nth(2)) {
                    let value = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                    if value == "application/vnd.soia.streams+json" { return Err(714); }
                    if value.len() < 100 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"/.+-".contains(&b)) {
                        mime = value;
                    }
                }
            }
        }
        Ok(Self { original, url, title, mime, duration, metadata })
    }

    pub fn hls(&self) -> bool {
        self.mime.contains("mpegurl") || self.url.path().to_ascii_lowercase().ends_with(".m3u8")
    }
}

// All operations run under Core playback admission. Only this interface may
// hand a validated item to the player, never arbitrary mpv arguments.
pub(super) trait Player {
    fn snapshot(&self) -> PlaybackSnapshotDto;
    fn busy(&self) -> bool;
    fn load(&self, key: &str, media: &Media, speed: f64) -> Result<(Relay, u64), Fault>;
    fn command(&self, command: Command) -> Result<(), Fault>;
}

// Sample steady playback independently for each SOAP action. Keep every
// poll around EOF so we can see which replies preceded Stop or a new URI.
#[derive(Default)]
struct PollLog<T> {
    count: u64,
    last: Option<(T, Instant)>,
}

impl<T: PartialEq> PollLog<T> {
    fn record(&mut self, value: T, detailed: bool) -> bool {
        self.count += 1;
        if !detailed && self.last.as_ref().is_some_and(|(last, at)| {
            *last == value && at.elapsed() < POLL_LOG_INTERVAL
        }) {
            return false;
        }
        self.last = Some((value, Instant::now()));
        true
    }
}

pub(super) struct Session {
    pub network: Network,
    owner: Ipv4Addr,
    media: Media,
    inherit_speed: bool,
    pub key: String,
    pub generation: u64,
    buffering_since: Option<Instant>,
    seeking: Option<(f64, Instant)>,
    pending_pause: Option<(bool, Instant)>,
    relay: Option<Relay>,
    ready: bool,
    seekable: bool,
    seek: Option<f64>,
    paused: Option<bool>,
    result: Option<End>,
    since: Instant,
    transport_polls: PollLog<&'static str>,
    position_polls: PollLog<Option<u64>>,
    next: Option<Arc<soap::DeliveryReceipt>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End { Natural, Stopped, Error }

impl Session {
    pub fn active(&self) -> bool { self.relay.is_some() }

    pub fn owned_by(&self, network: Network, peer: Ipv4Addr) -> bool {
        self.owner == peer && self.network == network
    }

    pub fn reserved(&self) -> bool {
        self.active() || (self.result.is_none() && !self.expired())
    }

    pub fn matches(&self, generation: u64, key: &str) -> bool {
        self.active() && self.generation == generation && self.key == key
    }

    pub fn expired(&self) -> bool {
        let limit = if self.result.is_some() { RETAIN_RESULT } else { WAIT_FOR_PLAY };
        !self.active() && self.since.elapsed() >= limit
    }

    pub fn navigation(&self) -> Option<relay::ReceiverNavigation> {
        self.relay.as_ref().filter(|_| self.ready).map(Relay::navigation)
    }

    fn can_advance(&self, snapshot: &PlaybackSnapshotDto) -> bool {
        snapshot.playback_key.as_deref() == Some(&self.key)
            && self.navigation().is_some_and(|nav| nav.can_advance(snapshot.duration, snapshot.source_loading))
    }

    // The sender owns the playlist. Report the tail only to that controller,
    // without seeking mpv or changing the local progress or history.
    pub fn request_next(&mut self, snapshot: &PlaybackSnapshotDto) -> Option<Arc<soap::DeliveryReceipt>> {
        if self.next.is_some() {
            log::debug!("DLNA receiver next ignored generation={} reason=pending", self.generation);
            return None;
        }
        if !self.can_advance(snapshot) {
            log::debug!("DLNA receiver next unavailable generation={} ready={} live={} duration_s={:.3}",
                self.generation, self.ready, self.live(), snapshot.duration);
            return None;
        }
        let receipt = Arc::new(soap::DeliveryReceipt::new(NEXT_TIMEOUT));
        self.next = Some(receipt.clone());
        log::info!("DLNA receiver next requested generation={} position_s={:.3} duration_s={:.3} timeout_ms={}",
            self.generation, snapshot.position, snapshot.duration, NEXT_TIMEOUT.as_millis());
        Some(receipt)
    }

    pub fn cancel_next(&mut self, reason: &str) {
        if let Some(next) = self.next.take() {
            log::debug!("DLNA receiver next cancelled generation={} reason={reason}", self.generation);
            next.cancel();
        }
    }

    pub fn complete_next(&mut self, player: &impl Player, receipt: &Arc<soap::DeliveryReceipt>) {
        let Some(next) = self.next.take_if(|n| Arc::ptr_eq(n, receipt)) else { return; };
        // Admission may have been held past the deadline after a timely write.
        let Some(elapsed) = next.delivered_after() else {
            log::info!("DLNA receiver next timeout generation={} elapsed_ms={} playback_unchanged=true",
                self.generation, next.elapsed().as_millis());
            return;
        };
        let snapshot = player.snapshot();
        if !self.can_advance(&snapshot) {
            log::debug!("DLNA receiver next cancelled generation={} reason=playback_changed", self.generation);
            return;
        }
        if player.command(Command::Stop).is_err() {
            log::warn!("DLNA receiver next failed generation={} reason=stop_failed", self.generation);
            return;
        }
        log::info!("DLNA receiver next position sent generation={} elapsed_ms={} awaiting_sender=true",
            self.generation, elapsed.as_millis());
        self.finish(0, snapshot.duration);
    }

    fn pending_next(&self, snapshot: &PlaybackSnapshotDto) -> Option<&Arc<soap::DeliveryReceipt>> {
        // A poll queued ahead of completion must not undo an on-time tail report.
        self.next.as_ref().filter(|next| !next.timed_out() && self.can_advance(snapshot))
    }

    pub fn stall_reason(&mut self, buffering: bool) -> Option<String> {
        let relay = self.relay.as_ref()?;
        if let Some(id) = relay.failed_request() {
            return Some(format!("relay_failure request_id={id}"));
        }
        if !self.ready {
            let elapsed = self.since.elapsed();
            return (elapsed >= STALL_LIMIT).then(|| format!("load_timeout loading_ms={}", elapsed.as_millis()));
        }
        if !buffering {
            if let Some(start) = self.buffering_since.take() {
                log::debug!("DLNA receiver buffering ended generation={} elapsed_ms={}", self.generation, start.elapsed().as_millis());
            }
            return None;
        }
        let since = self.buffering_since.get_or_insert_with(|| {
            log::debug!("DLNA receiver buffering started generation={}", self.generation);
            Instant::now()
        });
        let elapsed = since.elapsed();
        (elapsed >= STALL_LIMIT).then(|| format!("buffer_timeout buffering_ms={}", elapsed.as_millis()))
    }

    pub fn finish(&mut self, reason: i32, duration: f64) {
        self.cancel_next("ended");
        if self.live() {
            self.media.duration = None;
        } else if self.ready && duration.is_finite() && duration > 0.0 {
            self.media.duration = Some(duration);
        }
        let result = match reason {
            0 if !self.ready || self.live() || self.relay.as_ref().and_then(Relay::failed_request).is_some() => End::Error,
            0 => End::Natural,
            4 => End::Error,
            _ => End::Stopped,
        };
        log::debug!("DLNA receiver finish generation={} reason={reason} result={result:?} active={} duration={} transport_polls={} position_polls={}",
            self.generation, self.active(), time(self.media.duration.unwrap_or_default()),
            self.transport_polls.count, self.position_polls.count);
        self.result = Some(result);
        self.relay = None;
        self.ready = false;
        self.buffering_since = None;
        self.seeking = None;
        self.pending_pause = None;
        self.seek = None;
        self.paused = None;
        self.since = Instant::now();
    }

    pub fn stop_locally(&mut self, duration: f64) {
        // Stop also ends speed inheritance in the gap after EOF. Preserve
        // a completed item's result for any controller still polling it.
        self.inherit_speed = false;
        if self.reserved() { self.finish(2, duration); }
    }

    fn live(&self) -> bool {
        self.relay.as_ref().is_some_and(|r| r.live.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub fn set_live_for_test(&self) {
        self.relay.as_ref().unwrap().live.store(true, Ordering::Relaxed);
    }

    fn seek_to(&mut self, player: &impl Player, position: f64) -> Result<(), Fault> {
        player.command(Command::SeekAbsolute { position })?;
        self.seeking = Some((position, Instant::now()));
        Ok(())
    }

    pub fn ready(&mut self, player: &impl Player, seekable: bool) -> Result<(), Fault> {
        if !self.active() || self.ready { return Ok(()); }
        self.ready = true;
        self.seekable = seekable && !self.live();
        if let Some(position) = self.seek.take().filter(|_| self.seekable) {
            self.seek_to(player, position)?;
        }
        let paused = self.paused.take().unwrap_or(false);
        if paused { player.command(Command::SetPaused { paused })?; }
        self.pending_pause = Some((paused, Instant::now()));
        Ok(())
    }

    fn phase(&mut self, snapshot: &PlaybackSnapshotDto) -> &'static str {
        if self.seeking.is_some_and(|(target, at)| {
            (snapshot.position - target).abs() <= 1.0 || at.elapsed() >= Duration::from_secs(3)
        }) { self.seeking = None; }
        if self.pending_pause.is_some_and(|(paused, at)| {
            snapshot.is_playing != paused || at.elapsed() >= Duration::from_secs(3)
        }) { self.pending_pause = None; }
        if !self.active() { "STOPPED" }
        // Some controllers only ask for position while the receiver reports PLAYING.
        else if self.pending_next(snapshot).is_some() { "PLAYING" }
        else if !self.ready || self.seeking.is_some() || self.pending_pause.is_some() || snapshot.is_buffering { "TRANSITIONING" }
        else if snapshot.is_playing { "PLAYING" }
        else { "PAUSED_PLAYBACK" }
    }

    fn transport(&mut self, player: &impl Player, call: &Call, snapshot: &PlaybackSnapshotDto) -> Reply {
        use Action::*;
        let duration = if self.live() { None }
            else if self.ready && snapshot.duration > 0.0 { Some(snapshot.duration) }
            else { self.media.duration };
        let total = duration.map(time).unwrap_or_else(|| time(0.0));
        let detailed = self.next.is_some() || self.result.is_some() || (self.ready && duration.is_some_and(|d| {
            d > 0.0 && d - snapshot.position <= POLL_LOG_TAIL_SECS
        }));
        match call.action() {
            Play if !self.active() => {
                self.key = format!("soia-receiver://{}", uuid::Uuid::new_v4());
                self.result = None;
                // DLNA Play Speed=1 is the normal transport mode. The user's local
                // playback rate survives Stop in the Core snapshot.
                let speed = if self.inherit_speed && snapshot.speed.is_finite() && snapshot.speed > 0.0 {
                    snapshot.speed
                } else { 1.0 };
                let (relay, generation) = player.load(&self.key, &self.media, speed)
                    .inspect_err(|_| self.finish(4, 0.0))?;
                log::debug!("DLNA receiver load generation={generation} playback_speed={speed} inherit_speed={}", self.inherit_speed);
                self.inherit_speed = true;
                self.generation = generation;
                self.relay = Some(relay);
                self.since = Instant::now();
                self.transport_polls = PollLog::default();
                self.position_polls = PollLog::default();
            }
            Play | Pause => {
                if !self.active() { return Err(701); }
                let paused = call.action() == Pause;
                if paused { self.cancel_next("pause"); }
                if self.ready {
                    player.command(Command::SetPaused { paused })?;
                    self.pending_pause = Some((paused, Instant::now()));
                } else { self.paused = Some(paused); }
            }
            Stop => {
                if self.active() { player.command(Command::Stop)?; }
                self.finish(2, snapshot.duration);
            }
            Seek => {
                if self.result.is_some() { return Err(701); }
                let position = parse_time(&call.args["Target"])?;
                if self.live() || (self.ready && !self.seekable) { return Err(710); }
                if duration.is_some_and(|d| position > d + 0.5) { return Err(711); }
                self.cancel_next("seek");
                if self.ready { self.seek_to(player, position)?; }
                else { self.seek = Some(position); }
            }
            GetTransportInfo => {
                let state = self.phase(snapshot);
                let status = if self.result == Some(End::Error) { "ERROR_OCCURRED" } else { "OK" };
                if self.transport_polls.record(state, detailed) {
                    log::debug!("DLNA receiver GetTransportInfo generation={} poll={} state={state} status={status} speed=1",
                        self.generation, self.transport_polls.count);
                }
                return Ok(vec![state.into(), status.into(), "1".into()]);
            }
            GetPositionInfo => {
                let position = if let Some(next) = self.pending_next(snapshot) {
                    // Never move a controller backwards if already in the final second.
                    let tail = time((snapshot.duration - 1.0).max(snapshot.position.min(snapshot.duration)));
                    call.delivery.on_sent(next.clone());
                    log::debug!("DLNA receiver next reporting tail generation={} RelTime={tail} TrackDuration={total}",
                        self.generation);
                    tail
                } else {
                    match self.result {
                        Some(End::Natural) => total.clone(),
                        // Zero after a manual stop is ambiguous to senders near the tail.
                        Some(End::Stopped) => NOT_IMPLEMENTED.into(),
                        _ if self.ready => time(snapshot.position),
                        _ => time(self.seek.unwrap_or(0.0)),
                    }
                };
                let absolute = if self.result == Some(End::Natural) { "END_OF_MEDIA".into() } else { position.clone() };
                if self.position_polls.record(duration.map(|d| d as u64), detailed) {
                    log::debug!("DLNA receiver GetPositionInfo generation={} poll={} TrackDuration={total} RelTime={position} AbsTime={absolute}",
                        self.generation, self.position_polls.count);
                }
                return Ok(vec!["1".into(), total, self.media.metadata.clone(), self.media.original.clone(),
                    position, absolute, "2147483647".into(), "2147483647".into()]);
            }
            GetMediaInfo => return Ok(media_info(Some(&self.media), total)),
            GetCurrentTransportActions => {
                let mut actions = if self.active() {
                    if self.phase(snapshot) == "PLAYING" { "Pause,Stop" } else { "Play,Stop" }
                } else { "Play" }.to_owned();
                if self.ready && self.seekable && !self.live() { actions.push_str(",Seek"); }
                return Ok(vec![actions]);
            }
            _ => return Err(401),
        }
        Ok(vec![])
    }
}

fn media_info(media: Option<&Media>, duration: String) -> Vec<String> {
    vec![if media.is_some() { "1" } else { "0" }.into(), duration,
        media.map(|m| m.original.clone()).unwrap_or_default(),
        media.map(|m| m.metadata.clone()).unwrap_or_default(), String::new(), String::new(),
        if media.is_some() { "NETWORK" } else { "NONE" }.into(), NOT_IMPLEMENTED.into(), NOT_IMPLEMENTED.into()]
}

pub(super) fn execute(
    session: &mut Option<Session>, player: &impl Player, network: Network, peer: Ipv4Addr,
    call: Call, media: Option<Media>,
) -> Reply {
    use Action::*;
    let snapshot = player.snapshot();
    if session.as_ref().is_some_and(|s| s.expired() || (s.active()
        && snapshot.playback_key.as_deref() != Some(&s.key))) {
        *session = None;
    }
    let owned = session.as_mut().filter(|s| s.owned_by(network, peer));
    match call.action() {
        GetProtocolInfo => Ok(vec![String::new(), SINK.into()]),
        GetCurrentConnectionIDs => Ok(vec!["0".into()]),
        GetCurrentConnectionInfo => {
            let mime = owned.map(|s| s.media.mime.as_str()).filter(|m| !m.is_empty()).unwrap_or("*");
            Ok(vec!["0".into(), "0".into(), format!("http-get:*:{mime}:*"), "".into(),
                "-1".into(), "Input".into(), "OK".into()])
        }
        GetDeviceCapabilities => Ok(vec!["NETWORK".into(), NOT_IMPLEMENTED.into(), NOT_IMPLEMENTED.into()]),
        GetTransportSettings => Ok(vec!["NORMAL".into(), NOT_IMPLEMENTED.into()]),
        GetVolume => Ok(vec![snapshot.volume.clamp(0.0, 100.0).round().to_string()]),
        GetMute => Ok(vec![u8::from(snapshot.muted).to_string()]),
        GetTransportInfo if owned.is_none() => {
            log::debug!("DLNA receiver GetTransportInfo owner=false state=NO_MEDIA_PRESENT status=OK speed=1");
            Ok(vec!["NO_MEDIA_PRESENT".into(), "OK".into(), "1".into()])
        }
        GetCurrentTransportActions if owned.is_none() => Ok(vec![String::new()]),
        GetMediaInfo if owned.is_none() => Ok(media_info(None, time(0.0))),
        GetPositionInfo if owned.is_none() => {
            log::debug!("DLNA receiver GetPositionInfo owner=false TrackDuration=0:00:00 RelTime={NOT_IMPLEMENTED} AbsTime={NOT_IMPLEMENTED}");
            Ok(vec!["0".into(), time(0.0), "".into(), "".into(),
                NOT_IMPLEMENTED.into(), NOT_IMPLEMENTED.into(), "2147483647".into(), "2147483647".into()])
        }
        SetAVTransportURI => {
            let media = media.ok_or(402u16)?;
            // Some senders issue Stop between items, others replace the URI directly.
            // An expired session or another controller starts at normal speed.
            let inherit_speed = owned.is_some_and(|s| s.inherit_speed);
            let other_controller = session.as_ref().is_some_and(|s| {
                !s.owned_by(network, peer) && s.reserved()
            });
            if snapshot.source_loading || other_controller { return Err(701); }
            if let Some(current) = session.as_mut().filter(|s| s.active()) {
                player.command(Command::Stop)?;
                current.cancel_next("replaced");
            } else if player.busy() { return Err(701); }
            *session = Some(Session {
                owner: peer, network, media, inherit_speed, key: String::new(), relay: None,
                generation: 0, buffering_since: None, seeking: None, pending_pause: None,
                ready: false, seekable: false, seek: None, paused: None,
                result: None, since: Instant::now(),
                transport_polls: PollLog::default(), position_polls: PollLog::default(),
                next: None,
            });
            Ok(vec![])
        }
        action => {
            let current = owned.ok_or(701u16)?;
            let query = matches!(action, GetTransportInfo | GetPositionInfo | GetMediaInfo | GetCurrentTransportActions);
            if !query && (snapshot.source_loading || (!current.active() && player.busy())) {
                return Err(701);
            }
            match action {
                SetVolume | SetMute => {
                    if !current.active() { return Err(701); }
                    let command = if action == SetVolume {
                        let volume = call.args["DesiredVolume"].parse::<u8>().ok().filter(|v| *v <= 100).ok_or(402u16)?;
                        Command::SetVolume { volume: f64::from(volume) }
                    } else {
                        let muted = match call.args["DesiredMute"].to_ascii_lowercase().as_str() {
                            "1" | "true" | "yes" => true,
                            "0" | "false" | "no" => false,
                            _ => return Err(402),
                        };
                        Command::SetMuted { muted }
                    };
                    player.command(command)?;
                    Ok(vec![])
                }
                _ => current.transport(player, &call, &snapshot),
            }
        }
    }
}
