use super::super::{
    CastAdapterSession, CastLoadError, CastLoadGuard, CastMediaDescriptor, CastProtocolAdapter, CastProtocolCommand,
    CastReceiverStatus,
};
use futures_util::future::BoxFuture;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use serde_json::{json, Value};
use soia_protocol::{
    CastCapabilitiesDto, CastDeviceDto, CastErrorCodeDto, CastErrorDto, CastPhaseDto,
    CastProtocolDto,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time;
use tokio_rustls::{client::TlsStream, TlsConnector};

const CAST_SERVICE: &str = "_googlecast._tcp.local";
const MDNS_MULTICAST: &str = "224.0.0.251:5353";
const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const CAST_PORT: u16 = 8009;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_CAST_FRAME: usize = 1024 * 1024;
const CAST_V2_PROTOCOL_VERSION: u64 = 0;
const CAST_STRING_PAYLOAD_TYPE: u64 = 0;
const RECEIVER_ID: &str = "receiver-0";
const SENDER_ID: &str = "sender-0";
const DEFAULT_MEDIA_RECEIVER_APP_ID: &str = "CC1AD845";
const CONNECTION_NAMESPACE: &str = "urn:x-cast:com.google.cast.tp.connection";
const HEARTBEAT_NAMESPACE: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const RECEIVER_NAMESPACE: &str = "urn:x-cast:com.google.cast.receiver";
const MEDIA_NAMESPACE: &str = "urn:x-cast:com.google.cast.media";

#[derive(Clone)]
struct ChromecastDevice {
    address: String,
    port: u16,
}

pub(crate) struct ChromecastAdapter {
    devices: Mutex<HashMap<String, ChromecastDevice>>,
    sessions: AsyncMutex<HashMap<String, Arc<AsyncMutex<CastConnection>>>>,
}

impl ChromecastAdapter {
    pub(crate) fn new() -> Self {
        Self {
            devices: Mutex::new(HashMap::new()),
            sessions: AsyncMutex::new(HashMap::new()),
        }
    }

    async fn session(&self, session: &CastAdapterSession) -> Result<Arc<AsyncMutex<CastConnection>>, CastErrorDto> {
        self.sessions
            .lock()
            .await
            .get(&session.id)
            .cloned()
            .ok_or_else(|| device_error(
                CastErrorCodeDto::DeviceDisconnected,
                "Chromecast connection is no longer available",
                Some(&session.device_id),
            ))
    }
}

impl CastProtocolAdapter for ChromecastAdapter {
    fn protocol(&self) -> CastProtocolDto { CastProtocolDto::Chromecast }

    fn discover<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CastDeviceDto>, CastErrorDto>> {
        Box::pin(async move {
            let found = discover_chromecasts().await.map_err(|error| {
                log::debug!("Chromecast mDNS discovery failed: {error}");
                device_error(CastErrorCodeDto::DiscoveryFailed, "Chromecast discovery failed", None)
            })?;
            let mut devices = Vec::with_capacity(found.len());
            let mut cached = HashMap::new();
            for discovered in found {
                cached.insert(
                    discovered.id.clone(),
                    ChromecastDevice { address: discovered.address.clone(), port: discovered.port },
                );
                devices.push(CastDeviceDto {
                    id: discovered.id,
                    protocol: CastProtocolDto::Chromecast,
                    name: discovered.name,
                    model_name: discovered.model_name,
                    address: discovered.address,
                    capabilities: CastCapabilitiesDto { play: true, pause: true, seek: true, stop: true, volume: true },
                    last_seen_at: unix_time_secs(),
                });
            }
            *self.devices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = cached;
            Ok(devices)
        })
    }

    fn connect<'a>(&'a self, device: &'a CastDeviceDto) -> BoxFuture<'a, Result<CastAdapterSession, CastErrorDto>> {
        Box::pin(async move {
            let endpoint = self
                .devices
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&device.id)
                .cloned()
                .ok_or_else(|| device_error(
                    CastErrorCodeDto::ConnectionFailed,
                    "Chromecast discovery data is no longer available; scan again",
                    Some(&device.id),
                ))?;
            let connection = CastConnection::connect(&endpoint.address, endpoint.port)
                .await
                .map_err(|error| {
                    log::warn!("Chromecast TLS connection failed for {}: {error}", device.id);
                    device_error(CastErrorCodeDto::ConnectionFailed, "Could not connect to Chromecast", Some(&device.id))
                })?;
            log::info!("Chromecast Cast V2 TLS connection established for {}", device.id);
            let session = CastAdapterSession { id: uuid::Uuid::new_v4().to_string(), device_id: device.id.clone() };
            self.sessions.lock().await.insert(session.id.clone(), Arc::new(AsyncMutex::new(connection)));
            Ok(session)
        })
    }

    fn load<'a>(&'a self, session: &'a CastAdapterSession, media: &'a CastMediaDescriptor, guard: CastLoadGuard<'a>) -> BoxFuture<'a, Result<Option<CastReceiverStatus>, CastLoadError>> {
        Box::pin(async move {
            let connection = self.session(session).await?;
            let mut connection = connection.lock().await;
            connection.load(media, guard).await.map_err(|error| {
                match error {
                    CastLoadFailure::BeforeReceiverChange(message) => {
                        cast_error(CastErrorCodeDto::LoadFailed, &message, &session.device_id).into()
                    }
                    CastLoadFailure::ReceiverMayHaveChanged(message) => CastLoadError::ReceiverMayHaveChanged(
                        cast_error(CastErrorCodeDto::LoadFailed, &message, &session.device_id),
                    ),
                }
            })
        })
    }

    fn command<'a>(&'a self, session: &'a CastAdapterSession, command: CastProtocolCommand) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
        Box::pin(async move {
            let connection = self.session(session).await?;
            let mut connection = connection.lock().await;
            connection.command(command).await.map_err(|error| cast_error(CastErrorCodeDto::CommandFailed, &error, &session.device_id))
        })
    }

    fn status<'a>(&'a self, session: &'a CastAdapterSession) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
        Box::pin(async move {
            let connection = self.session(session).await?;
            let mut connection = connection.lock().await;
            connection.status().await.map_err(|error| cast_error(CastErrorCodeDto::DeviceDisconnected, &error, &session.device_id))
        })
    }

    fn disconnect<'a>(&'a self, session: &'a CastAdapterSession) -> BoxFuture<'a, Result<(), CastErrorDto>> {
        Box::pin(async move {
            if let Some(connection) = self.sessions.lock().await.remove(&session.id) {
                let mut connection = connection.lock().await;
                let _ = connection.close().await;
            }
            Ok(())
        })
    }
}

struct CastConnection<Stream = TlsStream<TcpStream>> {
    stream: Stream,
    read_buffer: Vec<u8>,
    request_id: u64,
    transport_id: Option<String>,
    media_channel_open: bool,
    media_session_id: Option<u64>,
    // Neither session seen during a takeover can identify a new LOAD on this transport.
    replaced_session_ids: Option<[u64; 2]>,
    receiver_stop_revision: u64,
    receiver_stopped_media: Option<u64>,
    last_status: CastReceiverStatus,
}

impl CastConnection {
    async fn connect(address: &str, port: u16) -> Result<Self, String> {
        let stream = time::timeout(CONNECTION_TIMEOUT, TcpStream::connect((address, port)))
            .await
            .map_err(|_| "connection timed out".to_string())?
            .map_err(|_| "TCP connection failed".to_string())?;
        stream.set_nodelay(true).map_err(|_| "could not configure connection".to_string())?;
        let config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(ChromecastCertificateVerifier))
            .with_no_client_auth();
        let server_name = ServerName::try_from("chromecast.local")
            .map_err(|_| "invalid Chromecast TLS server name".to_string())?;
        let stream = time::timeout(CONNECTION_TIMEOUT, TlsConnector::from(Arc::new(config)).connect(server_name, stream))
            .await
            .map_err(|_| "TLS handshake timed out".to_string())?
            .map_err(|_| "TLS handshake failed".to_string())?;
        Ok(Self::with_stream(stream))
    }
}

impl<Stream: AsyncRead + AsyncWrite + Unpin> CastConnection<Stream> {
    fn with_stream(stream: Stream) -> Self {
        Self {
            stream,
            read_buffer: Vec::new(),
            request_id: 0,
            transport_id: None,
            media_channel_open: false,
            media_session_id: None,
            replaced_session_ids: None,
            receiver_stop_revision: 0,
            receiver_stopped_media: None,
            last_status: empty_status(CastPhaseDto::Connecting),
        }
    }

    async fn load(&mut self, media: &CastMediaDescriptor, guard: CastLoadGuard<'_>) -> Result<Option<CastReceiverStatus>, CastLoadFailure> {
        let stop_revision = self.receiver_stop_revision;
        let expected_media = AutoplayMedia::from_status(self.media_session_id, &self.last_status);
        let receiver_purpose = if guard.is_automatic() {
            CastResponsePurpose::AutoplayReceiverCheck(expected_media)
        } else {
            CastResponsePurpose::Command
        };
        if !self.load_still_current(guard, stop_revision) {
            return Ok(None);
        }
        log::info!("Chromecast: querying receiver status");
        self.connect_channel(RECEIVER_ID).await?;
        let receiver = self.receiver_request(json!({"type": "GET_STATUS"}), receiver_purpose).await;
        if !self.load_still_current(guard, stop_revision) {
            return Ok(None);
        }
        let receiver = receiver?;
        let transport_id = match default_receiver_transport_id(&receiver) {
            Some(transport_id) => {
                log::info!("Chromecast: reusing Default Media Receiver");
                transport_id
            }
            None if guard.is_automatic() && receiver_has_foreground_application(&receiver) =>
            {
                self.clear_media_channel();
                return Ok(None);
            }
            None => {
                log::info!("Chromecast: launching Default Media Receiver");
                let launched = self.receiver_request(json!({"type": "LAUNCH", "appId": DEFAULT_MEDIA_RECEIVER_APP_ID}), receiver_purpose).await;
                if !self.load_still_current(guard, stop_revision) {
                    return Ok(None);
                }
                let launched = launched?;
                if let Some(transport_id) = default_receiver_transport_id(&launched) {
                    transport_id
                } else {
                    let status = self.receiver_request(json!({"type": "GET_STATUS"}), receiver_purpose).await;
                    if !self.load_still_current(guard, stop_revision) {
                        return Ok(None);
                    }
                    let status = status?;
                    default_receiver_transport_id(&status).ok_or_else(|| "Chromecast did not start Default Media Receiver".to_string())?
                }
            }
        };
        if !self.load_still_current(guard, stop_revision) {
            return Ok(None);
        }
        self.connect_channel(&transport_id).await?;
        let same_transport = self.transport_id.as_deref() == Some(transport_id.as_str());
        if guard.is_automatic() {
            let mut expected = expected_media;
            if !same_transport {
                expected.session_id = None;
            }
            if self.last_status.ended_naturally {
                expected.playing_endpoint = None;
            }
            let require_request_id = same_transport && !self.media_channel_open;
            let status = self.media_status_reply(&transport_id, expected, require_request_id).await;
            if !self.load_still_current(guard, stop_revision) {
                return Ok(None);
            }
            let status = status?;
            if same_transport && self.last_status.ended_naturally {
                expected.playing_endpoint = None;
            }
            if !expected.accepts(&status) {
                self.reject_autoplay(&status, same_transport);
                if self.transport_id.is_some() {
                    self.media_channel_open = true;
                }
                return Ok(None);
            }
        }
        let content_type = media.mime_type.as_deref().unwrap_or("application/octet-stream");
        let mut request = json!({
            "type": "LOAD",
            "autoplay": true,
            "currentTime": media.position.max(0.0),
            "media": {
                "contentId": media.url,
                "contentType": content_type,
                "streamType": "BUFFERED",
                "metadata": { "metadataType": 0 }
            }
        });
        if let Some(title) = media.title.as_deref() {
            request["media"]["metadata"]["title"] = Value::String(title.to_string());
        }
        if let Some(duration) = media.duration.filter(|duration| duration.is_finite() && *duration > 0.0) {
            request["media"]["duration"] = json!(duration);
        }
        let fallback = CastReceiverStatus {
            position: Some(media.position.max(0.0)),
            duration: media.duration,
            volume: self.last_status.volume,
            muted: self.last_status.muted,
            ..empty_status(CastPhaseDto::Loading)
        };
        if !self.load_still_current(guard, stop_revision) {
            return Ok(None);
        }
        if !same_transport {
            self.clear_media_channel();
        }
        self.transport_id = Some(transport_id);
        self.media_channel_open = true;
        log::info!("Chromecast: sending media LOAD request");
        self.media_request(request, Some(fallback)).await.map(Some).map_err(|error| {
            if matches!(error, CastResponseError::Rejected) {
                CastLoadFailure::BeforeReceiverChange(error.into_message())
            } else {
                CastLoadFailure::ReceiverMayHaveChanged(error.into_message())
            }
        })
    }

    fn load_still_current(&self, guard: CastLoadGuard<'_>, stop_revision: u64) -> bool {
        guard.can_begin_receiver_load() && (!guard.is_automatic()
            || (!self.last_status.media_replaced && self.receiver_stopped_media.is_none()
                && self.receiver_stop_revision == stop_revision))
    }

    fn clear_media_channel(&mut self) {
        self.transport_id = None;
        self.media_channel_open = false;
        self.media_session_id = None;
        self.replaced_session_ids = None;
        self.receiver_stopped_media = None;
        self.last_status.ended_naturally = false;
    }

    fn record_receiver_stop(&mut self, media_session_id: Option<u64>) {
        if media_session_id.is_some() {
            self.receiver_stopped_media = media_session_id;
        }
        self.receiver_stop_revision = self.receiver_stop_revision.wrapping_add(1);
    }

    fn reject_autoplay(&mut self, payload: &Value, same_transport: bool) {
        let reported_id = payload.pointer("/status/0/mediaSessionId").and_then(Value::as_u64);
        if same_transport && reported_id.is_some() && reported_id == self.media_session_id {
            if let Ok(mut status) = receiver_status_from_media(payload, &self.last_status) {
                status.ended_naturally = false;
                if receiver_reports_stop(payload) {
                    self.record_receiver_stop(reported_id);
                }
                self.last_status = status;
                return;
            }
        }
        self.clear_media_channel();
    }

    async fn media_status_reply(
        &mut self,
        transport_id: &str,
        expected: AutoplayMedia,
        require_request_id: bool,
    ) -> Result<Value, String> {
        let request_id = self.next_request_id();
        self.send_json(transport_id, MEDIA_NAMESPACE, json!({"type": "GET_STATUS", "requestId": request_id})).await?;
        let purpose = CastResponsePurpose::AutoplayMediaCheck { expected, require_request_id };
        self.wait_for_response(request_id, MEDIA_NAMESPACE, transport_id, purpose)
            .await.map_err(CastResponseError::into_message)
    }

    async fn command(&mut self, command: CastProtocolCommand) -> Result<CastReceiverStatus, String> {
        // A queued control may race local restoration. Leave the other sender alone
        // and let Core finish the original session as a normal stop.
        if self.last_status.media_replaced {
            return Ok(self.last_status.clone());
        }
        match command {
            CastProtocolCommand::SetVolume { volume } => {
                if !volume.is_finite() || !(0.0..=100.0).contains(&volume) {
                    return Err("volume must be between 0 and 100".to_string());
                }
                let receiver = self.receiver_request(json!({"type": "SET_VOLUME", "volume": {"level": volume / 100.0}}), CastResponsePurpose::Command).await?;
                self.apply_receiver_volume(&receiver);
                Ok(self.last_status.clone())
            }
            CastProtocolCommand::SetMuted { muted } => {
                let receiver = self.receiver_request(json!({"type": "SET_VOLUME", "volume": {"muted": muted}}), CastResponsePurpose::Command).await?;
                self.apply_receiver_volume(&receiver);
                Ok(self.last_status.clone())
            }
            CastProtocolCommand::Play => self.media_request(media_command("PLAY", self.media_session_id, None), None).await.map_err(CastResponseError::into_message),
            CastProtocolCommand::Pause => self.media_request(media_command("PAUSE", self.media_session_id, None), None).await.map_err(CastResponseError::into_message),
            CastProtocolCommand::Stop => self.media_request(media_command("STOP", self.media_session_id, None), None).await.map_err(CastResponseError::into_message),
            CastProtocolCommand::SeekAbsolute { position } => {
                if !position.is_finite() || position < 0.0 { return Err("seek position must be non-negative".to_string()); }
                self.media_request(media_command("SEEK", self.media_session_id, Some(position)), None).await.map_err(CastResponseError::into_message)
            }
            CastProtocolCommand::SeekRelative { seconds } => {
                if !seconds.is_finite() || !(-600.0..=600.0).contains(&seconds) { return Err("relative seek must be within 600 seconds".to_string()); }
                self.media_request(media_command("SEEK", self.media_session_id, Some((self.last_status.position.unwrap_or_default() + seconds).max(0.0))), None).await.map_err(CastResponseError::into_message)
            }
        }
    }

    async fn status(&mut self) -> Result<CastReceiverStatus, String> {
        if self.last_status.media_replaced {
            return Ok(self.last_status.clone());
        }
        if !self.media_channel_open {
            if self.transport_id.is_some() && self.last_status.phase == CastPhaseDto::Stopped {
                let mut status = self.last_status.clone();
                status.seekable = false;
                return Ok(status);
            }
            return self.confirmed_finish().ok_or_else(|| "Chromecast receiver session ended".to_string());
        }
        self.media_request(json!({"type": "GET_STATUS"}), None).await.map_err(CastResponseError::into_message)
    }

    fn confirmed_finish(&self) -> Option<CastReceiverStatus> {
        let mut finished = self.last_status.ended_naturally.then(|| self.last_status.clone())?;
        finished.seekable = false;
        Some(finished)
    }

    async fn close(&mut self) -> Result<(), String> {
        if self.media_channel_open {
            if let Some(transport_id) = self.transport_id.clone() {
                let _ = self.send_json(&transport_id, CONNECTION_NAMESPACE, json!({"type": "CLOSE"})).await;
            }
        }
        let _ = self.send_json(RECEIVER_ID, CONNECTION_NAMESPACE, json!({"type": "CLOSE"})).await;
        self.stream.shutdown().await.map_err(|_| "could not close Chromecast connection".to_string())
    }

    async fn connect_channel(&mut self, destination_id: &str) -> Result<(), String> {
        self.send_json(destination_id, CONNECTION_NAMESPACE, json!({"type": "CONNECT"})).await
    }

    async fn receiver_request(&mut self, mut payload: Value, purpose: CastResponsePurpose<'_>) -> Result<Value, String> {
        let request_id = self.next_request_id();
        payload["requestId"] = json!(request_id);
        self.send_json(RECEIVER_ID, RECEIVER_NAMESPACE, payload).await?;
        self.wait_for_response(request_id, RECEIVER_NAMESPACE, RECEIVER_ID, purpose)
            .await.map_err(CastResponseError::into_message)
    }

    async fn media_request(
        &mut self,
        mut payload: Value,
        load_fallback: Option<CastReceiverStatus>,
    ) -> Result<CastReceiverStatus, CastResponseError> {
        let transport_id = self.transport_id.clone().filter(|_| self.media_channel_open)
            .ok_or_else(|| "Chromecast media channel is unavailable".to_string())?;
        let request_type = payload.get("type").and_then(Value::as_str);
        let is_status_poll = request_type == Some("GET_STATUS");
        let is_stop = request_type == Some("STOP");
        let is_load = load_fallback.is_some();
        let load_content_id = payload.pointer("/media/contentId").and_then(Value::as_str).map(str::to_owned);
        let response_purpose = load_content_id.as_deref().map(CastResponsePurpose::Load)
            .unwrap_or(CastResponsePurpose::Command);
        let previously_finished = self.last_status.ended_naturally;
        let stop_revision = self.receiver_stop_revision;
        let request_id = self.next_request_id();
        payload["requestId"] = json!(request_id);
        self.send_json(&transport_id, MEDIA_NAMESPACE, payload).await?;
        let response = match self.wait_for_response(request_id, MEDIA_NAMESPACE, &transport_id, response_purpose).await {
            Ok(response) => response,
            Err(error) => {
                if is_status_poll && matches!(&error, CastResponseError::Timeout | CastResponseError::MediaChannelClosed) {
                    if self.receiver_stop_revision != stop_revision {
                        self.last_status.ended_naturally = false;
                        return Ok(self.last_status.clone());
                    }
                    if let Some(finished) = self.confirmed_finish() {
                        return Ok(finished);
                    }
                }
                return Err(error);
            }
        };
        let mut status = match load_fallback {
            Some(fallback) => {
                let status = receiver_status_from_media(&response, &fallback)?;
                if status.phase == CastPhaseDto::Stopped && !status.ended_naturally {
                    if receiver_reports_stop(&response) {
                        return Err(CastResponseError::Rejected);
                    }
                    return Err("Chromecast did not confirm the media load".to_string().into());
                }
                status
            }
            None => {
                let finished_during_poll = is_status_poll && !previously_finished && self.last_status.ended_naturally;
                receiver_status_after_reply(&response, &self.last_status, self.media_session_id, finished_during_poll)?
            }
        };
        let reported_media_session_id = response.pointer("/status/0/mediaSessionId").and_then(Value::as_u64);
        let replied_media = reported_media_session_id.or(self.media_session_id);
        let concerns_stopped_media = self.receiver_stopped_media
            .is_some_and(|stopped| replied_media.is_none_or(|id| id == stopped));
        if is_status_poll && self.receiver_stop_revision != stop_revision && concerns_stopped_media {
            // The receiver can sample a GET_STATUS reply before reporting a stop. Preserve
            // the newer explicit terminal notification when that earlier reply arrives last.
            status = self.last_status.clone();
            status.ended_naturally = false;
        }
        let is_active = matches!(status.phase, CastPhaseDto::Playing | CastPhaseDto::Paused | CastPhaseDto::Buffering);
        let correlated = response.get("requestId").and_then(Value::as_u64) == Some(request_id);
        if is_load {
            self.receiver_stopped_media = None;
            self.replaced_session_ids = None;
        } else if is_stop || (status.phase == CastPhaseDto::Stopped && receiver_reports_stop(&response)) {
            self.record_receiver_stop(replied_media);
        } else if is_active && (correlated || !is_status_poll) {
            self.receiver_stopped_media = None;
        } else if concerns_stopped_media && (status.ended_naturally || is_active)
        {
            // An ID-less reply can arrive after the receiver has explicitly stopped this item.
            // Keep the stop across subsequent polls until playback is confirmed again.
            status = self.last_status.clone();
            status.phase = CastPhaseDto::Stopped;
            status.ended_naturally = false;
            status.seekable = false;
        }
        if is_stop || status.media_replaced {
            status.ended_naturally = false;
            if status.media_replaced {
                self.replaced_session_ids = self.media_session_id.zip(reported_media_session_id)
                    .map(|(original, replacement)| [original, replacement]);
            }
            self.media_session_id = None;
        } else if is_load || reported_media_session_id.is_some() {
            // An empty command or poll reply stops the timeline but cannot release the
            // session identity needed to detect a different sender on the next reply.
            self.media_session_id = reported_media_session_id;
        }
        self.last_status = status.clone();
        Ok(status)
    }

    fn apply_receiver_volume(&mut self, receiver: &Value) {
        if let Some(volume) = receiver.pointer("/status/volume") {
            if let Some(level) = volume.get("level").and_then(Value::as_f64) { self.last_status.volume = Some((level * 100.0).clamp(0.0, 100.0)); }
            if let Some(muted) = volume.get("muted").and_then(Value::as_bool) { self.last_status.muted = Some(muted); }
        }
    }

    fn next_request_id(&mut self) -> u64 { self.request_id = self.request_id.saturating_add(1); self.request_id }

    async fn send_json(&mut self, destination_id: &str, namespace: &str, payload: Value) -> Result<(), String> {
        let payload = serde_json::to_string(&payload).map_err(|_| "could not encode Chromecast request".to_string())?;
        let message = CastMessage { source_id: SENDER_ID.to_string(), destination_id: destination_id.to_string(), namespace: namespace.to_string(), payload: Some(payload) };
        write_cast_message(&mut self.stream, &message).await
    }

    async fn wait_for_response(
        &mut self,
        request_id: u64,
        namespace: &str,
        destination_id: &str,
        purpose: CastResponsePurpose<'_>,
    ) -> Result<Value, CastResponseError> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = time::timeout(remaining, read_cast_message(&mut self.stream, &mut self.read_buffer))
                .await
                .map_err(|_| CastResponseError::Timeout)??;
            if message.namespace == HEARTBEAT_NAMESPACE && message.payload_type().as_deref() == Some("PING") {
                self.send_json(&message.source_id, HEARTBEAT_NAMESPACE, json!({"type": "PONG"})).await?;
                continue;
            }
            if message.namespace == CONNECTION_NAMESPACE && message.payload_type().as_deref() == Some("CLOSE") {
                if message.source_id == RECEIVER_ID {
                    self.clear_media_channel();
                    return Err("Chromecast receiver closed the connection".to_string().into());
                }
                if self.transport_id.as_deref() == Some(message.source_id.as_str()) {
                    // Keep the old identity so late terminal notifications can still disprove
                    // EOF while asking the receiver which application channel is open now.
                    self.media_channel_open = false;
                }
                if namespace == MEDIA_NAMESPACE && message.source_id == destination_id {
                    return Err(CastResponseError::MediaChannelClosed);
                }
                continue;
            }
            let is_current_media_channel = message.namespace == MEDIA_NAMESPACE
                && self.transport_id.as_deref() == Some(message.source_id.as_str());
            if message.namespace != namespace && !is_current_media_channel { continue; }
            let payload = match message.payload.as_deref() { Some(payload) => parse_cast_json(payload)?, None => continue };
            if is_current_media_channel {
                if let Some(terminal) = terminal_media_notification(&payload, self.media_session_id, &self.last_status) {
                    // GET_STATUS may return an empty list after the receiver drops the media.
                    // Remember the latest explicit idle reason without completing the request.
                    if !terminal.ended_naturally {
                        self.record_receiver_stop(self.media_session_id);
                    } else if self.receiver_stopped_media == self.media_session_id {
                        continue;
                    }
                    self.last_status = terminal;
                    continue;
                }
            }
            if message.namespace == MEDIA_NAMESPACE
                && payload.get("type").and_then(Value::as_str) == Some("MEDIA_STATUS")
                && payload.get("requestId").and_then(Value::as_u64) == Some(0)
            {
                match purpose {
                    CastResponsePurpose::AutoplayReceiverCheck(expected)
                        if is_current_media_channel && self.media_channel_open && expected.conflicts(&payload) =>
                    {
                        self.reject_autoplay(&payload, true);
                        self.receiver_stop_revision = self.receiver_stop_revision.wrapping_add(1);
                        return Err("Chromecast playback changed during automatic navigation".to_string().into());
                    }
                    CastResponsePurpose::AutoplayMediaCheck { expected, .. }
                        if message.source_id == destination_id && expected.conflicts(&payload) =>
                    {
                        return Ok(payload);
                    }
                    _ => {}
                }
            }
            if message.namespace != namespace
                || (namespace == MEDIA_NAMESPACE && message.source_id != destination_id)
                || !response_matches_request(&payload, request_id, namespace)
            {
                // Cast V2 status notifications may be emitted independently of a command. Do not
                // let a delayed notification complete a newer in-flight request.
                continue;
            }
            if let Some(error_type) = payload.get("type").and_then(Value::as_str)
                .filter(|kind| kind.contains("ERROR") || matches!(*kind, "LOAD_FAILED" | "INVALID_REQUEST"))
            {
                log::debug!("Chromecast receiver returned {error_type}");
                return Err(CastResponseError::Rejected);
            }
            if payload.get("requestId").and_then(Value::as_u64) == Some(request_id) {
                return Ok(payload);
            }
            // Some third-party receivers (including older AirScreen builds) omit requestId from
            // status replies. There is only one in-flight request per adapter connection, so the
            // matching namespace and response kind are still unambiguous here.
            if namespace == RECEIVER_NAMESPACE && payload.get("type").and_then(Value::as_str) == Some("RECEIVER_STATUS") {
                log::debug!("Chromecast receiver status did not include requestId; accepting sequential response");
                return Ok(payload);
            }
            if namespace == MEDIA_NAMESPACE && payload.get("type").and_then(Value::as_str) == Some("MEDIA_STATUS")
            {
                let matches = match purpose {
                    CastResponsePurpose::Load(content_id) => {
                        let known_ids = match &self.replaced_session_ids {
                            Some(ids) => ids.as_slice(),
                            None => self.media_session_id.as_slice(),
                        };
                        legacy_load_reply_matches(&payload, content_id, known_ids)
                    }
                    // A retired channel can still have a reply to the previous status request
                    // in flight. A request-ID-less status can veto a load on that channel.
                    CastResponsePurpose::AutoplayMediaCheck { mut expected, require_request_id } => {
                        if is_current_media_channel && self.last_status.ended_naturally {
                            expected.playing_endpoint = None;
                        }
                        expected.conflicts(&payload) || (!require_request_id && expected.accepts_legacy(&payload))
                    }
                    _ => legacy_media_reply_matches(&payload, self.media_session_id),
                };
                if matches {
                    log::debug!("Chromecast media status did not include requestId; accepting sequential response");
                    return Ok(payload);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum CastResponsePurpose<'a> {
    Command,
    Load(&'a str),
    AutoplayReceiverCheck(AutoplayMedia),
    AutoplayMediaCheck { expected: AutoplayMedia, require_request_id: bool },
}

enum CastResponseError {
    Timeout,
    MediaChannelClosed,
    Rejected,
    Failed(String),
}

impl CastResponseError {
    fn into_message(self) -> String {
        match self {
            Self::Timeout => "Chromecast request timed out".to_string(),
            Self::MediaChannelClosed => "Chromecast receiver closed the media channel".to_string(),
            Self::Rejected => "Chromecast rejected the request".to_string(),
            Self::Failed(message) => message,
        }
    }
}

#[derive(Debug)]
enum CastLoadFailure {
    BeforeReceiverChange(String),
    ReceiverMayHaveChanged(String),
}

impl From<String> for CastLoadFailure {
    fn from(message: String) -> Self {
        Self::BeforeReceiverChange(message)
    }
}

impl From<String> for CastResponseError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

#[derive(Debug)]
struct ChromecastCertificateVerifier;

impl ServerCertVerifier for ChromecastCertificateVerifier {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, RustlsError> { Ok(ServerCertVerified::assertion()) }
    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, signature: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            signature,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, signature: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            signature,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CastMessage { source_id: String, destination_id: String, namespace: String, payload: Option<String> }

impl CastMessage {
    fn payload_type(&self) -> Option<String> { self.payload.as_deref().and_then(|payload| serde_json::from_str::<Value>(payload).ok()).and_then(|payload| payload.get("type").and_then(Value::as_str).map(str::to_string)) }
}

async fn write_cast_message(stream: &mut (impl AsyncWrite + Unpin), message: &CastMessage) -> Result<(), String> {
    let frame = encode_cast_message(message)?;
    stream.write_all(&(frame.len() as u32).to_be_bytes()).await.map_err(|_| "Chromecast connection closed".to_string())?;
    stream.write_all(&frame).await.map_err(|_| "Chromecast connection closed".to_string())?;
    stream.flush().await.map_err(|_| "Chromecast connection closed".to_string())
}

async fn read_cast_message(
    stream: &mut (impl AsyncRead + Unpin),
    buffer: &mut Vec<u8>,
) -> Result<CastMessage, String> {
    let mut chunk = [0; 8192];
    loop {
        if let Some(header) = buffer.first_chunk::<4>() {
            let size = u32::from_be_bytes(*header) as usize;
            if size == 0 || size > MAX_CAST_FRAME {
                return Err("invalid Chromecast frame size".to_string());
            }
            if let Some(frame) = buffer.get(4..4 + size) {
                let message = decode_cast_message(frame);
                buffer.drain(..4 + size);
                return message;
            }
        }
        // read() is cancellation-safe and received bytes are retained between requests so a
        // GET_STATUS timeout cannot consume half a frame and corrupt the next receiver reply.
        let read = stream.read(&mut chunk).await.map_err(|_| "Chromecast connection closed".to_string())?;
        if read == 0 {
            return Err("Chromecast connection closed".to_string());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

fn encode_cast_message(message: &CastMessage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    put_varint_field(1, CAST_V2_PROTOCOL_VERSION, &mut out);
    put_string_field(2, &message.source_id, &mut out)?;
    put_string_field(3, &message.destination_id, &mut out)?;
    put_string_field(4, &message.namespace, &mut out)?;
    put_varint_field(5, CAST_STRING_PAYLOAD_TYPE, &mut out);
    if let Some(payload) = &message.payload { put_string_field(6, payload, &mut out)?; }
    Ok(out)
}

fn decode_cast_message(input: &[u8]) -> Result<CastMessage, String> {
    let mut offset = 0;
    let mut protocol_version = None;
    let mut source_id = None;
    let mut destination_id = None;
    let mut namespace = None;
    let mut payload_type = None;
    let mut payload = None;
    while offset < input.len() {
        let tag = read_varint(input, &mut offset)?;
        let field = tag >> 3;
        let wire = tag & 7;
        if wire == 2 {
            let len = read_varint(input, &mut offset)? as usize;
            let end = offset.checked_add(len).filter(|end| *end <= input.len()).ok_or_else(|| "invalid Chromecast protobuf length".to_string())?;
            if matches!(field, 2 | 3 | 4 | 6) {
                let value = std::str::from_utf8(&input[offset..end]).map_err(|_| "invalid Chromecast protobuf string".to_string())?.to_string();
                match field { 2 => source_id = Some(value), 3 => destination_id = Some(value), 4 => namespace = Some(value), 6 => payload = Some(value), _ => {} }
            }
            offset = end;
        } else if wire == 0 {
            let value = read_varint(input, &mut offset)?;
            match field { 1 => protocol_version = Some(value), 5 => payload_type = Some(value), _ => {} }
        }
        else { return Err("unsupported Chromecast protobuf field".to_string()); }
    }
    if protocol_version != Some(CAST_V2_PROTOCOL_VERSION) {
        return Err("unsupported Chromecast protocol version".to_string());
    }
    if payload_type != Some(CAST_STRING_PAYLOAD_TYPE) {
        return Err("unsupported Chromecast payload type".to_string());
    }
    Ok(CastMessage { source_id: source_id.ok_or_else(|| "Chromecast message has no source".to_string())?, destination_id: destination_id.unwrap_or_default(), namespace: namespace.ok_or_else(|| "Chromecast message has no namespace".to_string())?, payload })
}

fn put_varint_field(field: u64, value: u64, out: &mut Vec<u8>) { put_varint(field << 3, out); put_varint(value, out); }
fn put_string_field(field: u64, value: &str, out: &mut Vec<u8>) -> Result<(), String> { if value.len() > MAX_CAST_FRAME { return Err("Chromecast message field is too large".to_string()); } put_varint((field << 3) | 2, out); put_varint(value.len() as u64, out); out.extend_from_slice(value.as_bytes()); Ok(()) }
fn put_varint(mut value: u64, out: &mut Vec<u8>) { while value >= 0x80 { out.push((value as u8) | 0x80); value >>= 7; } out.push(value as u8); }
fn read_varint(input: &[u8], offset: &mut usize) -> Result<u64, String> { let mut result = 0u64; for shift in (0..64).step_by(7) { let byte = *input.get(*offset).ok_or_else(|| "truncated Chromecast protobuf".to_string())?; *offset += 1; result |= ((byte & 0x7f) as u64) << shift; if byte & 0x80 == 0 { return Ok(result); } } Err("invalid Chromecast protobuf varint".to_string()) }

fn parse_cast_json(payload: &str) -> Result<Value, String> { serde_json::from_str(payload).map_err(|_| "invalid Chromecast response".to_string()) }
fn response_matches_request(payload: &Value, request_id: u64, namespace: &str) -> bool {
    match payload.get("requestId").and_then(Value::as_u64) {
        Some(response_id) => response_id == request_id,
        None if namespace == RECEIVER_NAMESPACE => {
            payload.get("type").and_then(Value::as_str) == Some("RECEIVER_STATUS")
        }
        None if namespace == MEDIA_NAMESPACE => {
            payload.get("type").and_then(Value::as_str) == Some("MEDIA_STATUS")
        }
        None => false,
    }
}

fn legacy_load_reply_matches(payload: &Value, content_id: &str, known_ids: &[u64]) -> bool {
    let Some(media) = payload.pointer("/status/0") else { return false; };
    if let Some(reported_content_id) = media.pointer("/media/contentId").and_then(Value::as_str) {
        return reported_content_id == content_id;
    }
    // Without requestId or contentId only a new, active session distinguishes a LOAD
    // acknowledgement from a delayed status for a previously observed session.
    matches!(media.get("playerState").and_then(Value::as_str), Some("PLAYING" | "BUFFERING" | "PAUSED"))
        && media.get("mediaSessionId").and_then(Value::as_u64).is_some_and(|id| !known_ids.contains(&id))
}

fn legacy_media_reply_matches(payload: &Value, media_session_id: Option<u64>) -> bool {
    let Some(media) = payload.pointer("/status/0") else { return true; };
    let is_finished = media.get("idleReason").and_then(Value::as_str) == Some("FINISHED");
    match (media_session_id, media.get("mediaSessionId").and_then(Value::as_u64)) {
        (Some(active), Some(reported)) => active == reported,
        (None, Some(_)) => !is_finished,
        (_, None) => true,
    }
}
fn media_command(kind: &str, media_session_id: Option<u64>, current_time: Option<f64>) -> Value { let mut request = json!({"type": kind}); if let Some(id) = media_session_id { request["mediaSessionId"] = json!(id); } if let Some(time) = current_time { request["currentTime"] = json!(time); } request }
fn default_receiver_transport_id(payload: &Value) -> Option<String> {
    payload
        .pointer("/status/applications")
        .and_then(Value::as_array)
        .and_then(|applications| applications.iter().find(|application| application.get("appId").and_then(Value::as_str) == Some(DEFAULT_MEDIA_RECEIVER_APP_ID)))
        .and_then(|application| application.get("transportId").and_then(Value::as_str))
        .map(str::to_string)
}

fn receiver_has_foreground_application(payload: &Value) -> bool {
    payload.pointer("/status/applications").and_then(Value::as_array).is_some_and(|apps| {
        apps.iter().any(|app| app.get("isIdleScreen").and_then(Value::as_bool) != Some(true))
    })
}

#[derive(Clone, Copy)]
struct AutoplayMedia {
    session_id: Option<u64>,
    playing_endpoint: Option<f64>,
}

impl AutoplayMedia {
    fn from_status(session_id: Option<u64>, status: &CastReceiverStatus) -> Self {
        let playing_endpoint = status.duration.filter(|duration| {
            status.phase == CastPhaseDto::Playing && *duration > 0.0
                && status.position.is_some_and(|position| position >= *duration)
        });
        Self { session_id, playing_endpoint }
    }

    fn accepts(self, payload: &Value) -> bool {
        payload.get("status").and_then(Value::as_array).is_some_and(|statuses| {
            (!statuses.is_empty() || self.playing_endpoint.is_none())
                && statuses.iter().all(|media| self.matches_status(media, true))
        })
    }

    fn conflicts(self, payload: &Value) -> bool {
        payload.get("status").and_then(Value::as_array).is_some_and(|statuses| {
            statuses.iter().any(|media| !self.matches_status(media, false))
        })
    }

    fn accepts_legacy(self, payload: &Value) -> bool {
        let Some(session_id) = self.session_id else { return false; };
        payload.get("status").and_then(Value::as_array).is_some_and(|statuses| {
            !statuses.is_empty() && statuses.iter().all(|media| {
                media.get("mediaSessionId").and_then(Value::as_u64) == Some(session_id)
                    && self.matches_status(media, true)
                    && (media.get("idleReason").and_then(Value::as_str) == Some("FINISHED")
                        || media.get("playerState").and_then(Value::as_str) == Some("PLAYING"))
            })
        })
    }

    fn matches_status(self, media: &Value, require_position: bool) -> bool {
        let session_id = media.get("mediaSessionId").and_then(Value::as_u64);
        let same_media = session_id.is_some() && session_id == self.session_id;
        match media.get("playerState").and_then(Value::as_str) {
            Some("IDLE") => {
                let idle_reason = media.get("idleReason").and_then(Value::as_str);
                if self.playing_endpoint.is_some() {
                    same_media && idle_reason == Some("FINISHED")
                } else {
                    matches!(idle_reason, None | Some("FINISHED"))
                        && (same_media || (session_id.is_none() && media.get("media").is_none()))
                }
            }
            Some("PLAYING") if same_media => self.playing_endpoint.is_some_and(|duration| {
                let reported_duration = media.pointer("/media/duration").and_then(Value::as_f64);
                reported_duration.is_none_or(|reported| reported == duration)
                    && media.get("currentTime").and_then(Value::as_f64)
                        .map_or(!require_position, |position| position >= duration)
            }),
            _ => false,
        }
    }
}
fn empty_status(phase: CastPhaseDto) -> CastReceiverStatus { CastReceiverStatus { phase, position: None, duration: None, volume: None, muted: None, seekable: false, ended_naturally: false, observed_at: None, media_replaced: false, dlna_media_status: Default::default() } }

fn receiver_reports_stop(payload: &Value) -> bool {
    matches!(
        payload.pointer("/status/0/idleReason").and_then(Value::as_str),
        Some("CANCELLED" | "INTERRUPTED" | "ERROR"),
    )
}

fn terminal_media_notification(
    payload: &Value,
    media_session_id: Option<u64>,
    fallback: &CastReceiverStatus,
) -> Option<CastReceiverStatus> {
    let media_session_id = media_session_id?;
    if payload.get("requestId").and_then(Value::as_u64) != Some(0)
        || payload.get("type").and_then(Value::as_str) != Some("MEDIA_STATUS")
        || payload.pointer("/status/0/mediaSessionId").and_then(Value::as_u64) != Some(media_session_id)
        || payload.pointer("/status/0/playerState").and_then(Value::as_str) != Some("IDLE")
        || !matches!(
            payload.pointer("/status/0/idleReason").and_then(Value::as_str),
            Some("FINISHED" | "CANCELLED" | "INTERRUPTED" | "ERROR"),
        )
    {
        return None;
    }
    receiver_status_from_media(payload, fallback).ok()
}

fn receiver_status_after_reply(
    payload: &Value,
    previous_status: &CastReceiverStatus,
    media_session_id: Option<u64>,
    finished_during_poll: bool,
) -> Result<CastReceiverStatus, String> {
    let media = payload.pointer("/status/0");
    let reported_session_id = media.and_then(|media| media.get("mediaSessionId")).and_then(Value::as_u64);
    if previous_status.media_replaced
        || media_session_id.zip(reported_session_id).is_some_and(|(active, reported)| active != reported)
    {
        // The new sender's timeline must never replace the last confirmed local
        // position or duration. Only an explicit LOAD establishes a new timeline.
        return Ok(CastReceiverStatus {
            volume: previous_status.volume,
            muted: previous_status.muted,
            media_replaced: true,
            ..empty_status(CastPhaseDto::Stopped)
        });
    }
    let parsed = receiver_status_from_media(payload, previous_status)?;
    if !previous_status.ended_naturally {
        return Ok(parsed);
    }
    let retains_finished_media = media.is_none_or(|media| {
        let has_explicit_idle_reason = media.get("idleReason").and_then(Value::as_str).is_some();
        let is_idle = matches!(media.get("playerState").and_then(Value::as_str), None | Some("IDLE"));
        // An active reply can come from a sample taken just before the FINISHED notification.
        !has_explicit_idle_reason && (is_idle || finished_during_poll)
    });
    if !retains_finished_media {
        return Ok(parsed);
    }
    let mut finished = previous_status.clone();
    finished.seekable = false;
    Ok(finished)
}

fn receiver_status_from_media(payload: &Value, fallback: &CastReceiverStatus) -> Result<CastReceiverStatus, String> {
    let statuses = payload.get("status").and_then(Value::as_array).ok_or_else(|| "Chromecast did not return media status".to_string())?;
    let Some(status) = statuses.first() else {
        // STOP and GET_STATUS with no active media session legitimately return an empty status
        // array. Preserve the last confirmed position so Core can restore local playback there.
        let mut stopped = fallback.clone();
        stopped.phase = CastPhaseDto::Stopped;
        stopped.seekable = false;
        // An empty status is also returned after an explicit STOP.
        stopped.ended_naturally = false;
        return Ok(stopped);
    };
    let phase = match status.get("playerState").and_then(Value::as_str).unwrap_or("IDLE") { "PLAYING" => CastPhaseDto::Playing, "PAUSED" => CastPhaseDto::Paused, "BUFFERING" => CastPhaseDto::Buffering, _ => CastPhaseDto::Stopped };
    let position = status.get("currentTime").and_then(Value::as_f64).filter(|value| value.is_finite() && *value >= 0.0).or(fallback.position);
    let duration = status.pointer("/media/duration").and_then(Value::as_f64).filter(|value| value.is_finite() && *value > 0.0).or(fallback.duration);
    let volume = status.pointer("/volume/level").and_then(Value::as_f64).map(|level| (level * 100.0).clamp(0.0, 100.0)).or(fallback.volume);
    let muted = status.pointer("/volume/muted").and_then(Value::as_bool).or(fallback.muted);
    let ended_naturally = matches!(phase, CastPhaseDto::Stopped)
        && status.get("idleReason").and_then(Value::as_str) == Some("FINISHED");
    Ok(CastReceiverStatus { phase, position, duration, volume, muted, seekable: duration.is_some(), ended_naturally, observed_at: None, media_replaced: false, dlna_media_status: Default::default() })
}
fn device_error(code: CastErrorCodeDto, message: &str, device_id: Option<&str>) -> CastErrorDto { CastErrorDto { code, message: message.to_string(), device_id: device_id.map(str::to_string) } }
fn cast_error(code: CastErrorCodeDto, detail: &str, device_id: &str) -> CastErrorDto { log::warn!("Chromecast adapter error for {device_id}: {detail}"); let message = match code { CastErrorCodeDto::DeviceDisconnected => "Chromecast disconnected", CastErrorCodeDto::LoadFailed => "Chromecast could not load this media", _ => "Chromecast command failed" }; device_error(code, message, Some(device_id)) }
fn unix_time_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }

#[derive(Default)]
struct MdnsService { instance: String, advertised: bool, port: Option<u16>, target: Option<String>, txt: Vec<String>, source: Option<IpAddr> }
struct DiscoveredChromecast { id: String, name: String, model_name: Option<String>, address: String, port: u16 }
#[derive(Debug)]
enum MdnsData { Ptr(String), Srv(u16, String), Txt(Vec<String>), Address(IpAddr), Other }
#[derive(Debug)]
struct MdnsRecord { name: String, data: MdnsData }

async fn discover_chromecasts() -> Result<Vec<DiscoveredChromecast>, String> {
    let (socket, multicast_listener) = create_mdns_socket().await?;
    let target: SocketAddr = MDNS_MULTICAST.parse().map_err(|_| "invalid mDNS multicast address".to_string())?;
    send_mdns_query(&socket, target, &[(CAST_SERVICE, 12)], !multicast_listener).await?;
    let deadline = Instant::now() + DISCOVERY_TIMEOUT;
    let mut services: HashMap<String, MdnsService> = HashMap::new();
    let mut addresses: HashMap<String, Vec<IpAddr>> = HashMap::new();
    let mut requested = HashSet::new();
    let mut buffer = [0u8; 9000];
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok((size, source))) = time::timeout(remaining, socket.recv_from(&mut buffer)).await else { break; };
        let records = match parse_mdns_records(&buffer[..size]) { Ok(records) => records, Err(error) => { log::debug!("Malformed Chromecast mDNS response ignored: {error}"); continue; } };
        let mut questions = Vec::new();
        for record in records {
            match record.data {
                MdnsData::Ptr(instance) if record.name.eq_ignore_ascii_case(CAST_SERVICE) => {
                    let key = dns_key(&instance);
                    let service = services.entry(key.clone()).or_default();
                    service.instance = instance.clone(); service.advertised = true; service.source.get_or_insert(source.ip());
                    if requested.insert(format!("service:{key}")) { questions.extend([(instance.clone(), 33), (instance, 16)]); }
                }
                MdnsData::Srv(port, host) => { let key = dns_key(&record.name); let service = services.entry(key).or_default(); service.instance = record.name.clone(); service.port = Some(port); service.target = Some(host.clone()); if requested.insert(format!("host:{}", dns_key(&host))) { questions.extend([(host.clone(), 1), (host, 28)]); } }
                MdnsData::Txt(txt) => { let service = services.entry(dns_key(&record.name)).or_default(); service.instance = record.name; service.txt = txt; }
                MdnsData::Address(address) => { addresses.entry(dns_key(&record.name)).or_default().push(address); }
                _ => {}
            }
        }
        if !questions.is_empty() { let questions = questions.iter().map(|(name, kind)| (name.as_str(), *kind)).collect::<Vec<_>>(); send_mdns_query(&socket, target, &questions, !multicast_listener).await?; }
    }
    let mut devices = HashMap::new();
    for service in services.into_values().filter(|service| service.advertised) {
        let txt = txt_map(&service.txt);
        let Some(id) = txt.get("id").filter(|id| !id.is_empty()).cloned() else { continue; };
        let address = service.target.as_deref().and_then(|host| addresses.get(&dns_key(host))).and_then(|items| items.iter().find(|value| value.is_ipv4()).or_else(|| items.first())).copied().or(service.source).map(|address| address.to_string());
        let Some(address) = address else { continue; };
        let name = txt.get("fn").filter(|name| !name.is_empty()).cloned().unwrap_or_else(|| service_label(&service.instance));
        devices.entry(id.clone()).or_insert(DiscoveredChromecast { id, name, model_name: txt.get("md").cloned(), address, port: service.port.unwrap_or(CAST_PORT) });
    }
    let mut devices = devices.into_values().collect::<Vec<_>>();
    devices.sort_by(|left, right| left.name.cmp(&right.name).then_with(|| left.id.cmp(&right.id)));
    Ok(devices)
}

async fn create_mdns_socket() -> Result<(UdpSocket, bool), String> {
    match create_multicast_mdns_socket() { Ok(socket) => Ok((socket, true)), Err(error) => { log::debug!("Chromecast mDNS multicast listener unavailable, requesting unicast replies: {error}"); Ok((UdpSocket::bind("0.0.0.0:0").await.map_err(|_| "could not bind mDNS socket".to_string())?, false)) } }
}
fn create_multicast_mdns_socket() -> Result<UdpSocket, String> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(|_| "could not create mDNS socket".to_string())?;
    socket.set_reuse_address(true).map_err(|_| "could not configure mDNS socket".to_string())?;
    #[cfg(unix)] socket.set_reuse_port(true).map_err(|_| "could not configure mDNS socket".to_string())?;
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], 5353)).into()).map_err(|_| "could not bind mDNS multicast port".to_string())?;
    socket.join_multicast_v4(&MDNS_GROUP, &Ipv4Addr::UNSPECIFIED).map_err(|_| "could not join mDNS multicast group".to_string())?;
    socket.set_nonblocking(true).map_err(|_| "could not configure mDNS socket".to_string())?;
    let socket: std::net::UdpSocket = socket.into(); socket.set_multicast_loop_v4(true).map_err(|_| "could not configure mDNS socket".to_string())?; socket.set_multicast_ttl_v4(255).map_err(|_| "could not configure mDNS socket".to_string())?;
    UdpSocket::from_std(socket).map_err(|_| "could not initialize mDNS socket".to_string())
}
async fn send_mdns_query(socket: &UdpSocket, target: SocketAddr, questions: &[(&str, u16)], unicast: bool) -> Result<(), String> { let mut packet = Vec::new(); packet.extend_from_slice(&[0, 0, 0, 0]); packet.extend_from_slice(&(questions.len() as u16).to_be_bytes()); packet.extend_from_slice(&[0; 6]); for (name, kind) in questions { encode_dns_name(name, &mut packet)?; packet.extend_from_slice(&kind.to_be_bytes()); packet.extend_from_slice(&(if unicast { 0x8001u16 } else { 1u16 }).to_be_bytes()); } socket.send_to(&packet, target).await.map_err(|_| "could not send mDNS query".to_string()).map(|_| ()) }
fn parse_mdns_records(packet: &[u8]) -> Result<Vec<MdnsRecord>, String> { if packet.len() < 12 { return Ok(Vec::new()); } let mut offset = 12; let questions = read_u16(packet, 4)? as usize; let record_count = read_u16(packet, 6)? as usize + read_u16(packet, 8)? as usize + read_u16(packet, 10)? as usize; for _ in 0..questions { let (_, next) = read_dns_name(packet, offset)?; offset = next.checked_add(4).filter(|offset| *offset <= packet.len()).ok_or_else(|| "truncated mDNS question".to_string())?; } let mut records = Vec::new(); for _ in 0..record_count { let (name, next) = read_dns_name(packet, offset)?; offset = next; if offset + 10 > packet.len() { break; } let kind = read_u16(packet, offset)?; let len = read_u16(packet, offset + 8)? as usize; offset += 10; let end = offset.checked_add(len).filter(|end| *end <= packet.len()).ok_or_else(|| "truncated mDNS record".to_string())?; let data = match kind { 12 => MdnsData::Ptr(read_dns_name(packet, offset)?.0), 33 if len >= 6 => MdnsData::Srv(read_u16(packet, offset + 4)?, read_dns_name(packet, offset + 6)?.0), 16 => MdnsData::Txt(read_txt(&packet[offset..end])), 1 if len == 4 => MdnsData::Address(IpAddr::V4(Ipv4Addr::new(packet[offset], packet[offset + 1], packet[offset + 2], packet[offset + 3]))), 28 if len == 16 => { let mut bytes = [0; 16]; bytes.copy_from_slice(&packet[offset..end]); MdnsData::Address(IpAddr::V6(std::net::Ipv6Addr::from(bytes))) }, _ => MdnsData::Other }; records.push(MdnsRecord { name, data }); offset = end; } Ok(records) }
fn encode_dns_name(name: &str, out: &mut Vec<u8>) -> Result<(), String> { for label in name.trim_end_matches('.').split('.') { if label.len() > 63 { return Err("mDNS label is too long".to_string()); } out.push(label.len() as u8); out.extend_from_slice(label.as_bytes()); } out.push(0); Ok(()) }
fn read_dns_name(packet: &[u8], offset: usize) -> Result<(String, usize), String> { let mut labels = Vec::new(); let mut cursor = offset; let mut next = None; let mut jumps = 0; loop { let len = *packet.get(cursor).ok_or_else(|| "mDNS name exceeds packet".to_string())?; if len & 0xc0 == 0xc0 { let second = *packet.get(cursor + 1).ok_or_else(|| "truncated mDNS pointer".to_string())?; next.get_or_insert(cursor + 2); cursor = (((len & 0x3f) as usize) << 8) | second as usize; jumps += 1; if jumps > 16 { return Err("mDNS pointer loop".to_string()); } continue; } if len == 0 { return Ok((labels.join("."), next.unwrap_or(cursor + 1))); } cursor += 1; let end = cursor.checked_add(len as usize).filter(|end| *end <= packet.len()).ok_or_else(|| "truncated mDNS label".to_string())?; labels.push(String::from_utf8_lossy(&packet[cursor..end]).to_string()); cursor = end; } }
fn read_txt(data: &[u8]) -> Vec<String> { let mut values = Vec::new(); let mut offset = 0; while let Some(&len) = data.get(offset) { offset += 1; let end = offset + len as usize; if end > data.len() { break; } values.push(String::from_utf8_lossy(&data[offset..end]).to_string()); offset = end; } values }
fn read_u16(data: &[u8], offset: usize) -> Result<u16, String> { Ok(u16::from_be_bytes([*data.get(offset).ok_or_else(|| "truncated mDNS integer".to_string())?, *data.get(offset + 1).ok_or_else(|| "truncated mDNS integer".to_string())?])) }
fn dns_key(value: &str) -> String { value.trim_end_matches('.').to_ascii_lowercase() }
fn txt_map(items: &[String]) -> HashMap<String, String> { items.iter().filter_map(|item| item.split_once('=').map(|(key, value)| (key.to_ascii_lowercase(), value.to_string()))).collect() }
fn service_label(instance: &str) -> String { instance.split('.').next().filter(|value| !value.is_empty()).unwrap_or("Chromecast").to_string() }

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    fn mock_playing_cast() -> (CastConnection<DuplexStream>, DuplexStream) {
        let (sender, receiver) = tokio::io::duplex(4096);
        let mut sender = CastConnection::with_stream(sender);
        sender.transport_id = Some("media-old".to_string());
        sender.media_channel_open = true;
        sender.media_session_id = Some(3);
        sender.last_status = CastReceiverStatus {
            position: Some(55.0),
            duration: Some(60.0),
            ..empty_status(CastPhaseDto::Playing)
        };
        (sender, receiver)
    }

    fn from_receiver(source_id: &str, namespace: &str, payload: Value) -> CastMessage {
        CastMessage {
            source_id: source_id.to_string(),
            destination_id: SENDER_ID.to_string(),
            namespace: namespace.to_string(),
            payload: Some(payload.to_string()),
        }
    }

    fn finished_notification(media_session_id: u64) -> CastMessage {
        from_receiver("media-old", MEDIA_NAMESPACE, json!({
            "type": "MEDIA_STATUS",
            "requestId": 0,
            "status": [{"mediaSessionId": media_session_id, "playerState": "IDLE", "idleReason": "FINISHED", "currentTime": 60}],
        }))
    }

    async fn expect_request(
        receiver: &mut DuplexStream,
        buffer: &mut Vec<u8>,
        destination: &str,
        kind: &str,
    ) -> Value {
        let message = read_cast_message(receiver, buffer).await.unwrap();
        assert_eq!(message.destination_id, destination);
        let payload = parse_cast_json(message.payload.as_deref().unwrap()).unwrap();
        assert_eq!(payload["type"], kind);
        payload
    }

    fn next_media() -> CastMediaDescriptor {
        CastMediaDescriptor {
            url: "http://example.invalid/next.mp4".to_string(),
            title: None,
            mime_type: None,
            duration: None,
            position: 0.0,
        }
    }

    fn receiver_application_reply(request: &Value, transport_id: &str) -> CastMessage {
        from_receiver(RECEIVER_ID, RECEIVER_NAMESPACE, json!({
            "type": "RECEIVER_STATUS",
            "requestId": request["requestId"],
            "status": {"applications": [{"appId": DEFAULT_MEDIA_RECEIVER_APP_ID, "transportId": transport_id}]},
        }))
    }

    #[test]
    fn finished_media_channel_can_close_before_status_and_reopen_for_next_load() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (mut sender, mut receiver) = mock_playing_cast();
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                write_cast_message(&mut receiver, &finished_notification(3)).await.unwrap();
                let close = from_receiver("media-old", CONNECTION_NAMESPACE, json!({"type": "CLOSE"}));
                write_cast_message(&mut receiver, &close).await.unwrap();

                expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
                let status = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
                let backdrop = from_receiver(RECEIVER_ID, RECEIVER_NAMESPACE, json!({
                    "type": "RECEIVER_STATUS", "requestId": status["requestId"],
                    "status": {"applications": [{"appId": "E8C28D3C", "isIdleScreen": true}]},
                }));
                write_cast_message(&mut receiver, &backdrop).await.unwrap();
                let launch = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "LAUNCH").await;
                assert_eq!(launch["appId"], DEFAULT_MEDIA_RECEIVER_APP_ID);
                write_cast_message(&mut receiver, &receiver_application_reply(&launch, "media-new")).await.unwrap();
                expect_request(&mut receiver, &mut buffer, "media-new", "CONNECT").await;
                let status = expect_request(&mut receiver, &mut buffer, "media-new", "GET_STATUS").await;
                let empty = from_receiver("media-new", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": status["requestId"], "status": [],
                }));
                write_cast_message(&mut receiver, &empty).await.unwrap();
                let load = expect_request(&mut receiver, &mut buffer, "media-new", "LOAD").await;
                assert_eq!(load["media"]["contentId"], "http://example.invalid/next.mp4");
                write_cast_message(&mut receiver, &close).await.unwrap();
                write_cast_message(&mut receiver, &finished_notification(3)).await.unwrap();
                let playing = from_receiver("media-new", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS",
                    "requestId": load["requestId"],
                    "status": [{"mediaSessionId": 4, "playerState": "PLAYING"}],
                }));
                write_cast_message(&mut receiver, &playing).await.unwrap();
            };
            let sender_requests = async {
                let finished = sender.status().await.unwrap();
                assert!(finished.ended_naturally);
                assert_eq!(finished.position, Some(60.0));
                assert!(!sender.media_channel_open);
                assert!(sender.status().await.unwrap().ended_naturally);

                let playing = sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().unwrap();
                assert_eq!(playing.phase, CastPhaseDto::Playing);
                assert_eq!(playing.position, Some(0.0));
                assert!(!playing.ended_naturally);
                assert_eq!(sender.media_session_id, Some(4));
            };
            time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
        });
    }

    #[test]
    fn fresh_autoplay_check_ignores_uncorrelated_empty_status_on_known_transport() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            for (reopened, stopped) in [(false, false), (true, false), (false, true)] {
                let (mut sender, mut receiver) = mock_playing_cast();
                sender.media_channel_open = !reopened;
                sender.last_status.phase = CastPhaseDto::Stopped;
                sender.last_status.ended_naturally = true;
                let emulate_receiver = async {
                    let mut buffer = Vec::new();
                    expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
                    let request = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
                    write_cast_message(&mut receiver, &receiver_application_reply(&request, "media-old")).await.unwrap();
                    expect_request(&mut receiver, &mut buffer, "media-old", "CONNECT").await;
                    let request = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                    let empty = from_receiver("media-old", MEDIA_NAMESPACE, json!({"type": "MEDIA_STATUS", "status": []}));
                    write_cast_message(&mut receiver, &empty).await.unwrap();
                    let media = if stopped {
                        json!({"mediaSessionId": 3, "playerState": "IDLE", "idleReason": "INTERRUPTED", "currentTime": 56})
                    } else {
                        json!({"mediaSessionId": 3, "playerState": "PLAYING", "currentTime": 9})
                    };
                    let fresh = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                        "type": "MEDIA_STATUS", "requestId": request["requestId"], "status": [media],
                    }));
                    write_cast_message(&mut receiver, &fresh).await.unwrap();
                    if stopped {
                        let request = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                        let delayed = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                            "type": "MEDIA_STATUS", "status": [{"mediaSessionId": 3, "playerState": "IDLE", "idleReason": "FINISHED", "currentTime": 60}],
                        }));
                        write_cast_message(&mut receiver, &delayed).await.unwrap();
                        let empty = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                            "type": "MEDIA_STATUS", "requestId": request["requestId"], "status": [],
                        }));
                        write_cast_message(&mut receiver, &empty).await.unwrap();
                        let request = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                        let next_empty = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                            "type": "MEDIA_STATUS", "requestId": request["requestId"], "status": [],
                        }));
                        write_cast_message(&mut receiver, &next_empty).await.unwrap();
                    }
                };
                let sender_requests = async {
                    assert!(sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().is_none());
                    assert_eq!(sender.transport_id.as_deref(), Some("media-old"));
                    assert_eq!(sender.media_session_id, Some(3));
                    assert!(sender.media_channel_open);
                    assert!(!sender.last_status.ended_naturally);
                    if stopped {
                        for _ in 0..2 {
                            let status = sender.status().await.unwrap();
                            assert_eq!(status.phase, CastPhaseDto::Stopped);
                            assert_eq!(status.position, Some(56.0));
                            assert!(!status.ended_naturally);
                        }
                        assert!(sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().is_none());
                    } else {
                        assert_eq!(sender.last_status.phase, CastPhaseDto::Playing);
                        assert_eq!(sender.last_status.position, Some(9.0));
                    }
                };
                time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
            }
        });
    }

    #[test]
    fn only_replaying_the_same_media_can_finish_after_explicit_stop() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            for active_media in [3, 4] {
                let (mut sender, mut receiver) = mock_playing_cast();
                let emulate_receiver = async {
                    let mut buffer = Vec::new();
                    for media in [
                        json!({"mediaSessionId": 3, "playerState": "IDLE", "idleReason": "CANCELLED"}),
                        json!({"mediaSessionId": active_media, "playerState": "PLAYING", "currentTime": 2}),
                        json!({"mediaSessionId": active_media, "playerState": "IDLE", "idleReason": "FINISHED"}),
                    ] {
                        if active_media != 3 && media["idleReason"] == "FINISHED" {
                            break;
                        }
                        let request = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                        let status = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                            "type": "MEDIA_STATUS", "requestId": request["requestId"], "status": [media],
                        }));
                        write_cast_message(&mut receiver, &status).await.unwrap();
                    }
                };
                let sender_requests = async {
                    assert!(!sender.status().await.unwrap().ended_naturally);
                    assert_eq!(sender.receiver_stopped_media, Some(3));
                    let resumed = sender.status().await.unwrap();
                    if active_media == 3 {
                        assert_eq!(resumed.phase, CastPhaseDto::Playing);
                        assert!(sender.receiver_stopped_media.is_none());
                        assert!(sender.status().await.unwrap().ended_naturally);
                    } else {
                        assert!(resumed.media_replaced);
                        assert_eq!(resumed.phase, CastPhaseDto::Stopped);
                        assert_eq!(resumed.position, None);
                        assert!(!sender.status().await.unwrap().ended_naturally);
                    }
                };
                time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
            }
        });
    }

    #[test]
    fn same_media_replay_during_receiver_query_vetoes_autoplay() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (mut sender, mut receiver) = mock_playing_cast();
            sender.last_status.phase = CastPhaseDto::Stopped;
            sender.last_status.ended_naturally = true;
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
                let request = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
                let replay = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": 0,
                    "status": [{"mediaSessionId": 3, "playerState": "PLAYING", "currentTime": 5}],
                }));
                write_cast_message(&mut receiver, &replay).await.unwrap();
                write_cast_message(&mut receiver, &receiver_application_reply(&request, "media-old")).await.unwrap();
            };
            let sender_requests = async {
                assert!(sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().is_none());
                assert_eq!(sender.media_session_id, Some(3));
                assert_eq!(sender.last_status.phase, CastPhaseDto::Playing);
                assert_eq!(sender.last_status.position, Some(5.0));
            };
            time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
        });
    }

    #[test]
    fn freshly_confirmed_same_media_playing_endpoint_allows_autoplay() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (mut sender, mut receiver) = mock_playing_cast();
            sender.last_status.position = Some(60.0);
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
                let request = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
                let endpoint_broadcast = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": 0,
                    "status": [{"mediaSessionId": 3, "playerState": "PLAYING"}],
                }));
                write_cast_message(&mut receiver, &endpoint_broadcast).await.unwrap();
                write_cast_message(&mut receiver, &receiver_application_reply(&request, "media-old")).await.unwrap();
                expect_request(&mut receiver, &mut buffer, "media-old", "CONNECT").await;
                let status = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                let endpoint = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": status["requestId"],
                    "status": [{"mediaSessionId": 3, "playerState": "PLAYING", "currentTime": 60}],
                }));
                write_cast_message(&mut receiver, &endpoint).await.unwrap();
                let load = expect_request(&mut receiver, &mut buffer, "media-old", "LOAD").await;
                let playing = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": load["requestId"],
                    "status": [{"mediaSessionId": 4, "playerState": "PLAYING"}],
                }));
                write_cast_message(&mut receiver, &playing).await.unwrap();
            };
            let sender_requests = async {
                let playing = sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().unwrap();
                assert_eq!(playing.phase, CastPhaseDto::Playing);
                assert_eq!(sender.media_session_id, Some(4));
            };
            time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
        });
    }

    #[test]
    fn autoplay_leaves_replacement_media_playing_after_old_channel_closed() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (mut sender, mut receiver) = mock_playing_cast();
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                write_cast_message(&mut receiver, &finished_notification(3)).await.unwrap();
                let close = from_receiver("media-old", CONNECTION_NAMESPACE, json!({"type": "CLOSE"}));
                write_cast_message(&mut receiver, &close).await.unwrap();

                expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
                let status = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
                write_cast_message(&mut receiver, &receiver_application_reply(&status, "media-new")).await.unwrap();
                expect_request(&mut receiver, &mut buffer, "media-new", "CONNECT").await;
                let status = expect_request(&mut receiver, &mut buffer, "media-new", "GET_STATUS").await;
                let playing = from_receiver("media-new", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": status["requestId"],
                    "status": [{"mediaSessionId": 3, "playerState": "PLAYING", "currentTime": 9}],
                }));
                write_cast_message(&mut receiver, &playing).await.unwrap();
            };
            let sender_requests = async {
                assert!(sender.status().await.unwrap().ended_naturally);
                assert!(sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().is_none());
                assert!(sender.status().await.is_err());
                assert!(sender.command(CastProtocolCommand::Stop).await.is_err());
            };
            time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
        });
    }

    #[test]
    fn television_stop_during_receiver_query_retires_pending_autoplay() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (mut sender, mut receiver) = mock_playing_cast();
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                write_cast_message(&mut receiver, &finished_notification(3)).await.unwrap();
                let close = from_receiver("media-old", CONNECTION_NAMESPACE, json!({"type": "CLOSE"}));
                write_cast_message(&mut receiver, &close).await.unwrap();

                expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
                let poll = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
                let stopped = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": 0,
                    "status": [{"mediaSessionId": 3, "playerState": "IDLE", "idleReason": "CANCELLED"}],
                }));
                write_cast_message(&mut receiver, &stopped).await.unwrap();
                let receiver_status = from_receiver(RECEIVER_ID, RECEIVER_NAMESPACE, json!({
                    "type": "RECEIVER_STATUS", "requestId": poll["requestId"], "status": {"applications": []},
                }));
                write_cast_message(&mut receiver, &receiver_status).await.unwrap();
            };
            let sender_requests = async {
                assert!(sender.status().await.unwrap().ended_naturally);
                assert!(sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().is_none());
                let stopped = sender.status().await.unwrap();
                assert_eq!(stopped.phase, CastPhaseDto::Stopped);
                assert!(!stopped.ended_naturally);
            };
            time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
        });
    }

    #[test]
    fn legacy_empty_poll_cannot_acknowledge_a_load() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (mut sender, mut receiver) = mock_playing_cast();
            sender.receiver_stopped_media = Some(3);
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
                let status = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
                write_cast_message(&mut receiver, &receiver_application_reply(&status, "media-old")).await.unwrap();
                expect_request(&mut receiver, &mut buffer, "media-old", "CONNECT").await;
                expect_request(&mut receiver, &mut buffer, "media-old", "LOAD").await;

                for status in [json!([]), json!([{"mediaSessionId": 3, "playerState": "PLAYING"}]),
                    json!([{"mediaSessionId": 4, "playerState": "PLAYING"}])]
                {
                    let legacy = from_receiver("media-old", MEDIA_NAMESPACE, json!({"type": "MEDIA_STATUS", "status": status}));
                    write_cast_message(&mut receiver, &legacy).await.unwrap();
                }
            };
            let sender_requests = async {
                let loaded = sender.load(&next_media(), CastLoadGuard::UNGUARDED).await.unwrap().unwrap();
                assert_eq!(loaded.phase, CastPhaseDto::Playing);
                assert_eq!(sender.media_session_id, Some(4));
                assert!(sender.receiver_stopped_media.is_none());
            };
            time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
        });
    }

    #[test]
    fn status_timeout_keeps_confirmed_finish_and_a_partial_frame_for_the_next_poll() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (mut sender, mut receiver) = mock_playing_cast();
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                let original = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                write_cast_message(&mut receiver, &finished_notification(3)).await.unwrap();
                let delayed = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": original["requestId"], "status": [],
                }));
                let delayed = encode_cast_message(&delayed).unwrap();
                receiver.write_all(&(delayed.len() as u32).to_be_bytes()).await.unwrap();
                receiver.write_all(&delayed[..2]).await.unwrap();

                let fresh = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                receiver.write_all(&delayed[2..]).await.unwrap();
                let replay = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS",
                    "requestId": fresh["requestId"],
                    "status": [{"mediaSessionId": 3, "playerState": "PLAYING", "currentTime": 1}],
                }));
                write_cast_message(&mut receiver, &replay).await.unwrap();
            };
            let sender_requests = async {
                assert!(sender.status().await.unwrap().ended_naturally);
                let replay = sender.status().await.unwrap();
                assert_eq!(replay.phase, CastPhaseDto::Playing);
                assert_eq!(replay.position, Some(1.0));
                assert!(!replay.ended_naturally);
            };
            time::timeout(REQUEST_TIMEOUT + Duration::from_secs(2), async {
                tokio::join!(emulate_receiver, sender_requests);
            }).await.unwrap();
        });
    }

    #[test]
    fn later_terminal_notification_supersedes_eof_only_for_the_same_media() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            for (media_session_id, reason, reply) in [
                (3, "CANCELLED", json!([])),
                (3, "INTERRUPTED", json!([])),
                (3, "ERROR", json!([])),
                (4, "CANCELLED", json!([])),
                (3, "CANCELLED", json!([{"mediaSessionId": 3, "playerState": "IDLE", "idleReason": "FINISHED", "currentTime": 60}])),
                (3, "CANCELLED", json!([{"mediaSessionId": 3, "playerState": "PLAYING", "currentTime": 50}])),
            ] {
                let (mut sender, mut receiver) = mock_playing_cast();
                let emulate_receiver = async {
                    let poll = expect_request(&mut receiver, &mut Vec::new(), "media-old", "GET_STATUS").await;
                    write_cast_message(&mut receiver, &finished_notification(3)).await.unwrap();
                    let stopped = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                        "type": "MEDIA_STATUS",
                        "requestId": 0,
                        "status": [{"mediaSessionId": media_session_id, "playerState": "IDLE", "idleReason": reason, "currentTime": 56}],
                    }));
                    write_cast_message(&mut receiver, &stopped).await.unwrap();
                    let status_reply = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                        "type": "MEDIA_STATUS", "requestId": poll["requestId"], "status": reply,
                    }));
                    write_cast_message(&mut receiver, &status_reply).await.unwrap();
                };
                let ((), status) = time::timeout(Duration::from_secs(2), async {
                    tokio::join!(emulate_receiver, sender.status())
                }).await.unwrap();
                let status = status.unwrap();
                assert_eq!(status.phase, CastPhaseDto::Stopped);
                assert_eq!(status.ended_naturally, media_session_id != 3);
                assert_eq!(status.position, Some(if media_session_id == 3 { 56.0 } else { 60.0 }));
            }
        });
    }

    #[test]
    fn a_closed_receiver_or_unconfirmed_media_end_remains_an_error() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            for (finished_media, closed_channel) in [(3, None), (3, Some(RECEIVER_ID)), (2, Some("media-old"))] {
                let (mut sender, mut receiver) = mock_playing_cast();
                let emulate_receiver = async {
                    expect_request(&mut receiver, &mut Vec::new(), "media-old", "GET_STATUS").await;
                    write_cast_message(&mut receiver, &finished_notification(finished_media)).await.unwrap();
                    if let Some(source) = closed_channel {
                        let close = from_receiver(source, CONNECTION_NAMESPACE, json!({"type": "CLOSE"}));
                        write_cast_message(&mut receiver, &close).await.unwrap();
                    } else {
                        receiver.shutdown().await.unwrap();
                    }
                };
                let ((), status) = time::timeout(Duration::from_secs(2), async {
                    tokio::join!(emulate_receiver, sender.status())
                }).await.unwrap();
                assert!(status.is_err());
            }
        });
    }

    #[test]
    fn cast_v2_envelope_round_trips_without_protocol_leaks() {
        let message = CastMessage { source_id: SENDER_ID.to_string(), destination_id: RECEIVER_ID.to_string(), namespace: RECEIVER_NAMESPACE.to_string(), payload: Some(r#"{"type":"GET_STATUS","requestId":7}"#.to_string()) };
        assert_eq!(decode_cast_message(&encode_cast_message(&message).unwrap()).unwrap(), message);
    }

    #[test]
    fn cast_envelope_rejects_non_v2_protocol_versions() {
        let message = CastMessage { source_id: SENDER_ID.to_string(), destination_id: RECEIVER_ID.to_string(), namespace: RECEIVER_NAMESPACE.to_string(), payload: None };
        let mut frame = encode_cast_message(&message).unwrap();
        frame[1] = 1;

        assert_eq!(
            decode_cast_message(&frame).unwrap_err(),
            "unsupported Chromecast protocol version",
        );
    }

    #[test]
    fn media_status_maps_to_shared_receiver_status() {
        let status = receiver_status_from_media(&serde_json::from_str(r#"{"type":"MEDIA_STATUS","status":[{"mediaSessionId":3,"playerState":"PAUSED","currentTime":12.5,"media":{"duration":60},"volume":{"level":0.35,"muted":false}}]}"#).unwrap(), &empty_status(CastPhaseDto::Loading)).unwrap();
        assert_eq!(status.phase, CastPhaseDto::Paused); assert_eq!(status.position, Some(12.5)); assert_eq!(status.duration, Some(60.0)); assert_eq!(status.volume, Some(35.0)); assert!(status.seekable);
    }

    #[test]
    fn empty_media_status_maps_to_stopped_and_preserves_position() {
        let fallback = CastReceiverStatus {
            phase: CastPhaseDto::Playing,
            position: Some(42.5),
            duration: Some(120.0),
            volume: Some(35.0),
            muted: Some(false),
            seekable: true,
            ended_naturally: false,
            observed_at: None,
            media_replaced: false,
            dlna_media_status: Default::default(),
        };
        let status = receiver_status_from_media(
            &serde_json::from_str(r#"{"type":"MEDIA_STATUS","status":[]}"#).unwrap(),
            &fallback,
        )
        .unwrap();

        assert_eq!(status.phase, CastPhaseDto::Stopped);
        assert_eq!(status.position, Some(42.5));
        assert_eq!(status.duration, Some(120.0));
        assert!(!status.seekable);
    }

    #[test]
    fn only_finished_idle_reason_marks_chromecast_media_as_natural_eof() {
        let finished = receiver_status_from_media(
            &serde_json::from_str(
                r#"{"type":"MEDIA_STATUS","status":[{"playerState":"IDLE","idleReason":"FINISHED","currentTime":60,"media":{"duration":60}}]}"#,
            )
            .unwrap(),
            &empty_status(CastPhaseDto::Loading),
        )
        .unwrap();
        let cancelled = receiver_status_from_media(
            &serde_json::from_str(
                r#"{"type":"MEDIA_STATUS","status":[{"playerState":"IDLE","idleReason":"CANCELLED","currentTime":12,"media":{"duration":60}}]}"#,
            )
            .unwrap(),
            &empty_status(CastPhaseDto::Loading),
        )
        .unwrap();

        assert!(finished.ended_naturally);
        assert!(!cancelled.ended_naturally);
    }

    #[test]
    fn replacement_media_cannot_overwrite_the_local_timeline_or_signal_eof() {
        use crate::core::{playback_service::PlaybackService, state::PlaybackSnapshot};
        use crate::protocol::CastSnapshotDto;

        let current = CastReceiverStatus {
            position: Some(900.0), duration: Some(3600.0), ..empty_status(CastPhaseDto::Playing)
        };
        for (phase, position) in [("PLAYING", 0), ("PAUSED", 12), ("BUFFERING", 20)] {
            let poll = json!({"status": [{
                "mediaSessionId": 4, "playerState": phase, "currentTime": position, "media": {"duration": 32},
            }]});
            let replacement = receiver_status_after_reply(&poll, &current, Some(3), false).unwrap();
            let finished = json!({"status": [{
                "mediaSessionId": 4, "playerState": "IDLE", "idleReason": "FINISHED", "currentTime": 32,
            }]});
            let next = receiver_status_after_reply(&finished, &replacement, Some(4), false).unwrap();
            for sample in [replacement, next] {
                assert!(sample.media_replaced);
                assert_eq!(sample.phase, CastPhaseDto::Stopped);
                assert_eq!((sample.position, sample.duration), (None, None));
                assert!(!sample.seekable && !sample.ended_naturally);
                let mut local = PlaybackSnapshot {
                    position: 900.0, duration: 3600.0, is_playing: true, ..Default::default()
                };
                let snapshot = CastSnapshotDto {
                    phase: sample.phase, position: sample.position.unwrap_or_default(),
                    duration: sample.duration.unwrap_or_default(), ..Default::default()
                };
                PlaybackService::apply_cast_presentation(&mut local, &snapshot, sample.position, false);
                assert!(!local.is_playing);
                assert_eq!((local.position, local.duration), (900.0, 3600.0));
                assert_eq!(PlaybackService::cast_timeline_position(&snapshot, sample.position), None);
            }
        }
    }

    #[tokio::test]
    async fn takeover_after_empty_pause_reply_cannot_adopt_a_different_media_session() {
        for (reported_id, position, duration) in [(3, 901, 3600), (4, 0, 32)] {
            let (mut sender, mut receiver) = mock_playing_cast();
            sender.last_status.position = Some(900.0);
            sender.last_status.duration = Some(3600.0);
            let emulate_receiver = async {
                let mut buffer = Vec::new();
                let pause = expect_request(&mut receiver, &mut buffer, "media-old", "PAUSE").await;
                assert_eq!(pause["mediaSessionId"], 3);
                let empty = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": pause["requestId"], "status": [],
                }));
                write_cast_message(&mut receiver, &empty).await.unwrap();
                let poll = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
                let playing = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS", "requestId": poll["requestId"],
                    "status": [{"mediaSessionId": reported_id, "playerState": "PLAYING",
                        "currentTime": position, "media": {"duration": duration}}],
                }));
                write_cast_message(&mut receiver, &playing).await.unwrap();
            };
            let sender_requests = async {
                let empty = sender.command(CastProtocolCommand::Pause).await.unwrap();
                assert_eq!(empty.phase, CastPhaseDto::Stopped);
                assert_eq!((empty.position, empty.duration), (Some(900.0), Some(3600.0)));
                assert!(!empty.ended_naturally);

                let status = sender.status().await.unwrap();
                if reported_id == 3 {
                    assert!(!status.media_replaced);
                    assert_eq!(status.phase, CastPhaseDto::Playing);
                    assert_eq!((status.position, status.duration), (Some(901.0), Some(3600.0)));
                } else {
                    assert!(status.media_replaced);
                    assert_eq!(status.phase, CastPhaseDto::Stopped);
                    assert_eq!((status.position, status.duration), (None, None));
                    assert!(!status.ended_naturally);
                    assert!(sender.command(CastProtocolCommand::Stop).await.unwrap().media_replaced);
                }
            };
            time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn takeover_ignores_queued_controls_and_autoplay_until_an_explicit_load() {
        assert_load_after_takeover("media-old", 5, true).await;
    }

    #[tokio::test]
    async fn takeover_allows_legacy_load_with_a_new_session_or_a_different_transport() {
        assert_load_after_takeover("media-old", 5, false).await;
        assert_load_after_takeover("media-new", 4, false).await;
    }

    async fn assert_load_after_takeover(transport_id: &str, loaded_id: u64, include_request_id: bool) {
        let (mut sender, mut receiver) = mock_playing_cast();
        let emulate_receiver = async {
            let mut buffer = Vec::new();
            let poll = expect_request(&mut receiver, &mut buffer, "media-old", "GET_STATUS").await;
            let replacement = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                "type": "MEDIA_STATUS", "requestId": poll["requestId"],
                "status": [{"mediaSessionId": 4, "playerState": "PLAYING", "currentTime": 12}],
            }));
            write_cast_message(&mut receiver, &replacement).await.unwrap();

            // The next outbound request must belong to the explicit LOAD.
            expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "CONNECT").await;
            let status = expect_request(&mut receiver, &mut buffer, RECEIVER_ID, "GET_STATUS").await;
            write_cast_message(&mut receiver, &receiver_application_reply(&status, transport_id)).await.unwrap();
            expect_request(&mut receiver, &mut buffer, transport_id, "CONNECT").await;
            let load = expect_request(&mut receiver, &mut buffer, transport_id, "LOAD").await;
            // Neither the other sender's session nor our old session can acknowledge this LOAD.
            for id in [4, 3] {
                let delayed = from_receiver("media-old", MEDIA_NAMESPACE, json!({
                    "type": "MEDIA_STATUS",
                    "status": [{"mediaSessionId": id, "playerState": "PLAYING", "currentTime": 15}],
                }));
                write_cast_message(&mut receiver, &delayed).await.unwrap();
            }
            let mut playing = json!({
                "type": "MEDIA_STATUS",
                "status": [{"mediaSessionId": loaded_id, "playerState": "PLAYING", "currentTime": 7}],
            });
            if include_request_id {
                playing["requestId"] = load["requestId"].clone();
            }
            write_cast_message(&mut receiver, &from_receiver(transport_id, MEDIA_NAMESPACE, playing)).await.unwrap();
        };
        let sender_requests = async {
            assert!(sender.status().await.unwrap().media_replaced);
            assert_eq!(sender.media_session_id, None);
            assert!(sender.command(CastProtocolCommand::Stop).await.unwrap().media_replaced);
            assert!(sender.status().await.unwrap().media_replaced);
            assert!(sender.load(&next_media(), CastLoadGuard::new(true, &|| true)).await.unwrap().is_none());
            let loaded = sender.load(&next_media(), CastLoadGuard::UNGUARDED).await.unwrap().unwrap();
            assert!(!loaded.media_replaced);
            assert_eq!(loaded.phase, CastPhaseDto::Playing);
            assert_eq!(loaded.position, Some(7.0));
            assert_eq!(sender.media_session_id, Some(loaded_id));
            assert!(sender.replaced_session_ids.is_none());
        };
        time::timeout(Duration::from_secs(2), async { tokio::join!(emulate_receiver, sender_requests); }).await.unwrap();
    }

    #[test]
    fn retains_finished_notification_for_the_current_media_when_poll_is_empty() {
        let playing = empty_status(CastPhaseDto::Playing);
        let finished = json!({
            "type": "MEDIA_STATUS",
            "requestId": 0,
            "status": [{"mediaSessionId": 3, "playerState": "IDLE", "idleReason": "FINISHED"}],
        });
        assert!(terminal_media_notification(&finished, Some(4), &playing).is_none());
        assert!(!response_matches_request(&finished, 7, MEDIA_NAMESPACE));

        let observed = terminal_media_notification(&finished, Some(3), &playing).unwrap();
        let empty_poll = json!({"type": "MEDIA_STATUS", "requestId": 7, "status": []});
        let stopped = receiver_status_after_reply(&empty_poll, &observed, Some(3), true).unwrap();
        assert_eq!(stopped.phase, CastPhaseDto::Stopped);
        assert!(stopped.ended_naturally);
        assert!(!receiver_status_from_media(&empty_poll, &observed).unwrap().ended_naturally);
    }

    #[test]
    fn confirmed_eof_survives_an_ambiguous_poll_for_the_same_media() {
        let mut finished = empty_status(CastPhaseDto::Stopped);
        finished.position = Some(60.0);
        finished.ended_naturally = true;
        let mut poll = json!({
            "type": "MEDIA_STATUS",
            "requestId": 7,
            "status": [{"mediaSessionId": 3, "playerState": "IDLE", "currentTime": 0}],
        });
        let status = receiver_status_after_reply(&poll, &finished, Some(3), false).unwrap();
        assert!(status.ended_naturally);
        assert_eq!(status.position, Some(60.0));

        poll["status"][0]["playerState"] = json!("PLAYING");
        assert!(receiver_status_after_reply(&poll, &finished, Some(3), true).unwrap().ended_naturally);
        let replayed = receiver_status_after_reply(&poll, &finished, Some(3), false).unwrap();
        assert_eq!(replayed.phase, CastPhaseDto::Playing);
        assert!(!replayed.ended_naturally);

        poll["status"][0]["playerState"] = json!("IDLE");
        poll["status"][0]["idleReason"] = json!("CANCELLED");
        assert!(!receiver_status_after_reply(&poll, &finished, Some(3), true).unwrap().ended_naturally);

        poll["status"][0] = json!({"mediaSessionId": 4, "playerState": "IDLE", "idleReason": "FINISHED"});
        let different_media = receiver_status_after_reply(&poll, &finished, Some(3), true).unwrap();
        assert!(!different_media.ended_naturally);
        assert_eq!(different_media.position, None);
    }

    #[test]
    fn request_matching_rejects_delayed_status_notifications() {
        let delayed = json!({"type": "MEDIA_STATUS", "requestId": 6, "status": []});
        let compatible = json!({"type": "MEDIA_STATUS", "status": []});

        assert!(!response_matches_request(&delayed, 7, MEDIA_NAMESPACE));
        assert!(response_matches_request(&compatible, 7, MEDIA_NAMESPACE));
        assert!(!response_matches_request(&compatible, 7, RECEIVER_NAMESPACE));
    }

    #[test]
    fn legacy_reply_does_not_replace_another_media_session() {
        let mut reply = json!({
            "type": "MEDIA_STATUS",
            "status": [{"mediaSessionId": 3, "playerState": "IDLE", "idleReason": "FINISHED", "media": {"contentId": "first"}}],
        });
        assert!(legacy_media_reply_matches(&reply, Some(3)));
        assert!(!legacy_media_reply_matches(&reply, Some(4)));
        assert!(!legacy_load_reply_matches(&reply, "next", &[3]));
        assert!(legacy_load_reply_matches(&reply, "first", &[3, 4]));

        reply["status"][0] = json!({"mediaSessionId": 3, "playerState": "PLAYING"});
        assert!(!legacy_media_reply_matches(&reply, Some(4)));
        assert!(!legacy_load_reply_matches(&reply, "next", &[3, 4]));
        assert!(legacy_load_reply_matches(&reply, "next", &[]));
    }

    #[test]
    fn tls_verifier_advertises_legacy_cast_rsa_signatures() {
        assert!(ChromecastCertificateVerifier
            .supported_verify_schemes()
            .contains(&SignatureScheme::RSA_PKCS1_SHA256));
    }

    #[test]
    fn txt_device_id_is_stable_and_deduplicable() {
        let values = txt_map(&["id=01234567-89ab-cdef-0123-456789abcdef".to_string(), "fn=Living Room".to_string(), "md=Chromecast".to_string()]);
        assert_eq!(values.get("id").unwrap(), "01234567-89ab-cdef-0123-456789abcdef"); assert_eq!(values.get("fn").unwrap(), "Living Room");
    }

    #[test]
    fn sanitized_mdns_fixture_contains_ptr_srv_txt_and_address() {
        let service = "_googlecast._tcp.local";
        let instance = "Living Room._googlecast._tcp.local";
        let host = "living-room.local";
        let mut packet = vec![0x84, 0x00, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        let mut ptr = Vec::new(); encode_dns_name(instance, &mut ptr).unwrap(); append_record(&mut packet, service, 12, &ptr);
        let mut srv = vec![0, 0, 0, 0]; srv.extend_from_slice(&8009u16.to_be_bytes()); encode_dns_name(host, &mut srv).unwrap(); append_record(&mut packet, instance, 33, &srv);
        let mut txt = Vec::new(); for value in ["id=01234567-89ab-cdef-0123-456789abcdef", "fn=Living Room", "md=Chromecast"] { txt.push(value.len() as u8); txt.extend_from_slice(value.as_bytes()); } append_record(&mut packet, instance, 16, &txt);
        append_record(&mut packet, host, 1, &[192, 0, 2, 20]);
        let records = parse_mdns_records(&packet).unwrap();
        assert!(records.iter().any(|record| matches!(&record.data, MdnsData::Ptr(value) if value == instance)));
        assert!(records.iter().any(|record| matches!(&record.data, MdnsData::Srv(8009, value) if value == host)));
        assert!(records.iter().any(|record| matches!(&record.data, MdnsData::Address(IpAddr::V4(address)) if *address == Ipv4Addr::new(192, 0, 2, 20))));
    }

    fn append_record(packet: &mut Vec<u8>, name: &str, kind: u16, data: &[u8]) {
        encode_dns_name(name, packet).unwrap(); packet.extend_from_slice(&kind.to_be_bytes()); packet.extend_from_slice(&1u16.to_be_bytes()); packet.extend_from_slice(&120u32.to_be_bytes()); packet.extend_from_slice(&(data.len() as u16).to_be_bytes()); packet.extend_from_slice(data);
    }
}
