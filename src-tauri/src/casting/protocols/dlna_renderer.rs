use super::super::{
    CastAdapterSession, CastLoadError, CastLoadGuard, CastMediaDescriptor, CastProtocolAdapter,
    CastProtocolCommand, CastReceiverStatus, DlnaMediaStatus,
};
use crate::casting::discovery::ssdp;
use futures_util::future::{join_all, BoxFuture};
use roxmltree::Document;
use soia_protocol::{
    CastCapabilitiesDto, CastDeviceDto, CastErrorCodeDto, CastErrorDto, CastPhaseDto, CastProtocolDto,
};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{sleep, Instant};
use url::Url;

const DLNA_RENDERER_TARGET: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const DESCRIPTION_TIMEOUT: Duration = Duration::from_secs(2);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const LOAD_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const LOAD_CONFIRM_INTERVAL: Duration = Duration::from_millis(250);

pub(crate) struct DlnaRendererAdapter {
    descriptions: Mutex<HashMap<String, RendererDescription>>,
    sessions: Mutex<HashMap<String, DlnaSession>>,
}

struct DlnaSession {
    // A later SSDP scan can miss this renderer or report a different endpoint for its UDN.
    // Keep control and cleanup bound to the receiver selected at connect, even across reloads.
    description: RendererDescription,
    media: Option<DlnaMediaSession>,
}

#[derive(Clone)]
struct DlnaMediaSession {
    ownership: DlnaMediaOwnership,
    replaced: bool,
}

#[derive(Clone)]
enum DlnaMediaOwnership {
    Loaded(Url),
    Loading { previous: Option<Url>, incoming: Url },
}

impl DlnaMediaSession {
    fn loaded_url(&self) -> Option<&Url> {
        match &self.ownership {
            DlnaMediaOwnership::Loaded(url) => Some(url),
            DlnaMediaOwnership::Loading { .. } => None,
        }
    }

    fn owns_url(&self, url: &Url) -> bool {
        match &self.ownership {
            DlnaMediaOwnership::Loaded(current) => current == url,
            DlnaMediaOwnership::Loading { previous, incoming } => incoming == url || previous.as_ref() == Some(url),
        }
    }
}

impl DlnaRendererAdapter {
    #[cfg(test)]
    pub(crate) async fn discover_test_response(
        &self,
        client: &reqwest::Client,
        response: ssdp::SsdpResponse,
    ) -> Result<CastDeviceDto, String> {
        let renderer = discover_renderer(client, response).await?;
        self.descriptions.lock().unwrap().insert(renderer.device.id.clone(), renderer.description);
        Ok(renderer.device)
    }

    pub(crate) fn new() -> Self {
        Self {
            descriptions: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn description_for(&self, session: &CastAdapterSession) -> Result<RendererDescription, CastErrorDto> {
        self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&session.id)
            .map(|connected| connected.description.clone())
            .ok_or_else(|| session_closed(session))
    }

    fn media_session(&self, session_id: &str) -> Option<DlnaMediaSession> {
        self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)?.media.clone()
    }

    fn media_replaced(&self, session_id: &str, expected: Option<&DlnaMediaSession>, reported_url: Option<&Url>) -> bool {
        let mut sessions = self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(media) = sessions.get_mut(session_id).and_then(|session| session.media.as_mut()) else { return false; };
        if let Some(expected_url) = expected.and_then(DlnaMediaSession::loaded_url) {
            if media.loaded_url() == Some(expected_url) {
                media.replaced |= reported_url.is_some_and(|url| url != expected_url);
            }
        }
        media.replaced
    }

    async fn receiver_status(
        &self,
        session: &CastAdapterSession,
        client: &reqwest::Client,
        av_transport: &DlnaService,
        rendering_control: Option<&DlnaService>,
    ) -> Result<CastReceiverStatus, String> {
        let expected = self.media_session(&session.id);
        if expected.as_ref().is_some_and(|media| media.replaced) {
            return Ok(replaced_media_status());
        }
        let expected_url = expected.as_ref().and_then(DlnaMediaSession::loaded_url);
        let (status, reported_url) = read_receiver_status(client, av_transport, rendering_control, expected_url).await?;
        if self.media_replaced(&session.id, expected.as_ref(), reported_url.as_ref()) {
            return Ok(replaced_media_status());
        }
        Ok(status)
    }

    async fn cleanup_session(&self, session: &CastAdapterSession, verify_ownership: bool) {
        let connected = self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&session.id);
        let Some(DlnaSession { description, media: Some(media) }) = connected else { return; };
        if media.replaced { return; }
        let Some(av_transport) = description.services.av_transport else { return; };
        let Ok(client) = control_client() else { return; };
        if verify_ownership || matches!(media.ownership, DlnaMediaOwnership::Loading { .. }) {
            // The write may have reached the receiver. Its transport URI must still belong
            // to this session before we can send a Stop.
            if !read_cleanup_media_uri(&client, &av_transport).await.is_some_and(|url| media.owns_url(&url)) {
                return;
            }
        }
        let _ = stop(&client, &av_transport).await;
    }
}

impl CastProtocolAdapter for DlnaRendererAdapter {
    fn protocol(&self) -> CastProtocolDto { CastProtocolDto::Dlna }

    fn discover<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CastDeviceDto>, CastErrorDto>> {
        Box::pin(async move {
            let responses = ssdp::discover(DLNA_RENDERER_TARGET, DISCOVERY_TIMEOUT)
                .await
                .map_err(|error| discovery_error(&error))?;
            let client = reqwest::Client::builder()
                .timeout(DESCRIPTION_TIMEOUT)
                .build()
                .map_err(|error| discovery_error(&error.to_string()))?;
            let descriptions = join_all(responses.into_iter().map(|response| {
                let client = client.clone();
                async move { discover_renderer(&client, response).await }
            }))
            .await;

            let mut discovered = descriptions
                .into_iter()
                .filter_map(|result| match result {
                    Ok(renderer) => Some(renderer),
                    Err(error) => {
                        log::debug!("DLNA MediaRenderer response ignored: {}", error);
                        None
                    }
                })
                .collect::<Vec<_>>();
            discovered.sort_by(|left, right| {
                left.device
                    .name
                    .cmp(&right.device.name)
                    .then_with(|| left.device.id.cmp(&right.device.id))
            });
            discovered.dedup_by(|left, right| left.device.id == right.device.id);
            let descriptions = discovered
                .iter()
                .map(|renderer| (renderer.device.id.clone(), renderer.description.clone()))
                .collect();
            *self
                .descriptions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = descriptions;
            let devices = discovered
                .into_iter()
                .map(|renderer| renderer.device)
                .collect();
            Ok(devices)
        })
    }

    fn connect<'a>(
        &'a self,
        device: &'a CastDeviceDto,
    ) -> BoxFuture<'a, Result<CastAdapterSession, CastErrorDto>> {
        Box::pin(async move {
            let mut description = self
                .descriptions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&device.id)
                .cloned()
                .ok_or_else(|| {
                    device_error(
                        CastErrorCodeDto::ConnectionFailed,
                        "DLNA device description is no longer available; scan again",
                        Some(&device.id),
                    )
                })?;
            let Some(av_transport) = &description.services.av_transport else {
                return Err(device_error(
                    CastErrorCodeDto::DeviceUnsupported,
                    "DLNA device does not advertise AVTransport",
                    Some(&device.id),
                ));
            };
            if av_transport.control_url.host_str() != Some(device.address.as_str()) {
                return Err(device_error(
                    CastErrorCodeDto::ConnectionFailed,
                    "DLNA device address changed; scan again",
                    Some(&device.id),
                ));
            }
            if let Some(connection_manager) = &description.services.connection_manager {
                description.sink_protocols = match control_client() {
                    Ok(client) => match get_protocol_info(&client, connection_manager).await {
                        Ok(sink_protocols) => sink_protocols,
                        Err(error) => {
                            log::debug!(
                                "DLNA MediaRenderer GetProtocolInfo unavailable for {}: {}",
                                device.id,
                                error
                            );
                            None
                        }
                    },
                    Err(error) => {
                        log::debug!(
                            "DLNA MediaRenderer control client unavailable for {}: {}",
                            device.id,
                            error
                        );
                        None
                    }
                };
            }
            let session = CastAdapterSession {
                id: uuid::Uuid::new_v4().to_string(),
                device_id: device.id.clone(),
            };
            self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(session.id.clone(), DlnaSession { description, media: None });
            Ok(session)
        })
    }

    fn load<'a>(
        &'a self,
        session: &'a CastAdapterSession,
        media: &'a CastMediaDescriptor,
        guard: CastLoadGuard<'a>,
    ) -> BoxFuture<'a, Result<Option<CastReceiverStatus>, CastLoadError>> {
        Box::pin(async move {
            let description = self.description_for(session)?;
            let av_transport = description.services.av_transport.ok_or_else(|| {
                device_error(
                    CastErrorCodeDto::LoadFailed,
                    "DLNA device does not advertise AVTransport",
                    Some(&session.device_id),
                )
            })?;
            // if let (Some(sink_protocols), Some(mime_type)) =
            //     (description.sink_protocols.as_ref(), media.mime_type.as_deref())
            // {
            //     if !sink_protocols.supports_mime_type(mime_type) {
            //         return Err(device_error(
            //             CastErrorCodeDto::MediaUnavailable,
            //             "DLNA device does not advertise support for this media format",
            //             Some(&session.device_id),
            //         ));
            //     }
            // }
            let client = control_client().map_err(|error| {
                device_error(
                    CastErrorCodeDto::LoadFailed,
                    &error,
                    Some(&session.device_id),
                )
            })?;
            if !guard.can_begin_receiver_load() {
                return Ok(None);
            }
            let incoming = Url::parse(&media.url).map_err(|_| {
                device_error(CastErrorCodeDto::LoadFailed, "invalid DLNA media URI", Some(&session.device_id))
            })?;
            let expected_media = self.media_session(&session.id);
            if expected_media.as_ref().is_some_and(|media| media.replaced) {
                return Err(CastLoadError::ReceiverStateChanged(replaced_media_status()));
            }
            if guard.is_automatic() {
                let expected_url = expected_media.as_ref().and_then(DlnaMediaSession::loaded_url);
                let mut position_info = get_position_info(&client, &av_transport).await;
                if let Ok(info) = &mut position_info {
                    info.corroborate_end_media_uri(&client, &av_transport, expected_url).await;
                }
                // Check transport last so a replay during the position request vetoes this load.
                let transport = get_transport_info(&client, &av_transport).await;
                let reported_url = position_info.as_ref().ok().and_then(DlnaPositionInfo::reported_media_url);
                if self.media_replaced(&session.id, expected_media.as_ref(), reported_url) {
                    return Err(CastLoadError::ReceiverStateChanged(replaced_media_status()));
                }
                let transport = match transport {
                    Ok(transport) => transport,
                    Err(error) => {
                        log::debug!("DLNA could not confirm receiver before autoplay: {error}");
                        return Ok(None);
                    }
                };
                let position_info = match position_info {
                    Ok(position_info) => position_info,
                    Err(_) => {
                        if transport.phase != CastPhaseDto::Playing || transport.error {
                            let status = DlnaPositionInfo::unavailable().receiver_status(
                                transport, expected_url, None, std::time::Instant::now(),
                            );
                            return Err(CastLoadError::ReceiverStateChanged(status));
                        }
                        return Ok(None);
                    }
                };
                let status = position_info.receiver_status(
                    transport, expected_url, None, std::time::Instant::now(),
                );
                if !guard.accepts_receiver(&status) {
                    return Err(CastLoadError::ReceiverStateChanged(status));
                }
            }
            // Even a failed request can have reached the receiver. Core handles rollback
            // after this point because the old transport URI may already have been replaced.
            let receiver_changed = |error: String| CastLoadError::ReceiverMayHaveChanged(
                device_error(CastErrorCodeDto::LoadFailed, &error, Some(&session.device_id)),
            );
            if !guard.can_begin_receiver_load() {
                return Ok(None);
            }
            {
                let mut sessions = self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let connected = sessions.get_mut(&session.id).ok_or_else(|| session_closed(session))?;
                if connected.media.as_ref().is_some_and(|media| media.replaced) {
                    return Err(CastLoadError::ReceiverStateChanged(replaced_media_status()));
                }
                // Hide the active URI from ordinary polls during the write. Keep both candidates
                // for ownership checks if the write or subsequent Play fails.
                let previous = connected.media.as_ref().and_then(DlnaMediaSession::loaded_url).cloned();
                connected.media = Some(DlnaMediaSession {
                    ownership: DlnaMediaOwnership::Loading { previous, incoming: incoming.clone() },
                    replaced: false,
                });
            }
            set_av_transport_uri(&client, &av_transport, media).await.map_err(&receiver_changed)?;
            if !guard.is_current() {
                return Err(receiver_changed("playback load cancelled after setting receiver URI".into()));
            }
            play(&client, &av_transport).await.map_err(&receiver_changed)?;
            let position = if media.position > 0.0 && guard.is_current() {
                seek_absolute(&client, &av_transport, media.position).await.map_err(&receiver_changed)?;
                media.position
            } else {
                0.0
            };
            let phase = wait_for_load_confirmation(&client, &av_transport, guard)
                .await
                .map_err(receiver_changed)?;
            {
                let mut sessions = self.sessions.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let connected = sessions.get_mut(&session.id)
                    .ok_or_else(|| CastLoadError::ReceiverMayHaveChanged(session_closed(session)))?;
                connected.media = Some(DlnaMediaSession {
                    ownership: DlnaMediaOwnership::Loaded(incoming),
                    replaced: false,
                });
            }
            Ok(Some(CastReceiverStatus {
                phase,
                position: Some(position),
                duration: media.duration,
                observed_at: None,
                volume: None,
                muted: None,
                media_replaced: false,
                seekable: media
                    .duration
                    .is_some_and(|duration| duration.is_finite() && duration > 0.0),
                ended_naturally: false,
                dlna_media_status: DlnaMediaStatus::Unconfirmed,
            }))
        })
    }

    fn command<'a>(
        &'a self,
        session: &'a CastAdapterSession,
        command: CastProtocolCommand,
    ) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
        Box::pin(async move {
            if self.media_session(&session.id).is_some_and(|media| media.replaced) {
                return Ok(replaced_media_status());
            }
            let description = self.description_for(session)?;
            let rendering_control = description.services.rendering_control.clone();
            let av_transport = description.services.av_transport.ok_or_else(|| {
                device_error(
                    CastErrorCodeDto::CommandFailed,
                    "DLNA device does not advertise AVTransport",
                    Some(&session.device_id),
                )
            })?;
            let client = control_client().map_err(|error| {
                device_error(
                    CastErrorCodeDto::CommandFailed,
                    &error,
                    Some(&session.device_id),
                )
            })?;
            match command {
                CastProtocolCommand::Play => {
                    play(&client, &av_transport).await
                }
                CastProtocolCommand::Pause => {
                    pause(&client, &av_transport).await
                }
                CastProtocolCommand::Stop => {
                    stop(&client, &av_transport).await
                }
                CastProtocolCommand::SeekAbsolute { position } => {
                    seek_absolute(&client, &av_transport, position).await
                }
                CastProtocolCommand::SeekRelative { seconds } => {
                    if !seconds.is_finite() || !(-600.0..=600.0).contains(&seconds) {
                        return Err(device_error(
                            CastErrorCodeDto::CommandFailed,
                            "DLNA relative seek must be finite and within 600 seconds",
                            Some(&session.device_id),
                        ));
                    }
                    let position = get_position_info(&client, &av_transport)
                        .await
                        .map_err(|error| {
                            device_error(
                                CastErrorCodeDto::CommandFailed,
                                &error,
                                Some(&session.device_id),
                            )
                        })?
                        .position
                        .ok_or_else(|| {
                            device_error(
                                CastErrorCodeDto::CommandFailed,
                                "DLNA device did not report a seek position",
                                Some(&session.device_id),
                            )
                        })?;
                    seek_absolute(&client, &av_transport, (position + seconds).max(0.0))
                        .await
                }
                CastProtocolCommand::SetVolume { volume } => {
                    let rendering_control = rendering_control.as_ref().ok_or_else(|| {
                        device_error(
                            CastErrorCodeDto::CommandFailed,
                            "DLNA device does not advertise RenderingControl",
                            Some(&session.device_id),
                        )
                    })?;
                    set_volume(&client, rendering_control, volume).await.map(|_| ())
                }
                CastProtocolCommand::SetMuted { .. } => {
                    return Err(device_error(
                        CastErrorCodeDto::CommandFailed,
                        "this DLNA playback command is not available yet",
                        Some(&session.device_id),
                    ));
                }
            }
            .map_err(|error| {
                device_error(CastErrorCodeDto::CommandFailed, &error, Some(&session.device_id))
            })?;
            self.receiver_status(session, &client, &av_transport, rendering_control.as_ref())
                .await
                .map_err(|error| {
                    device_error(CastErrorCodeDto::CommandFailed, &error, Some(&session.device_id))
                })
        })
    }

    fn status<'a>(
        &'a self,
        session: &'a CastAdapterSession,
    ) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
        Box::pin(async move {
            if self.media_session(&session.id).is_some_and(|media| media.replaced) {
                return Ok(replaced_media_status());
            }
            let description = self.description_for(session)?;
            let av_transport = description.services.av_transport.ok_or_else(|| {
                device_error(
                    CastErrorCodeDto::CommandFailed,
                    "DLNA device does not advertise AVTransport",
                    Some(&session.device_id),
                )
            })?;
            let client = control_client().map_err(|error| {
                device_error(
                    CastErrorCodeDto::CommandFailed,
                    &error,
                    Some(&session.device_id),
                )
            })?;
            self.receiver_status(session, &client, &av_transport, description.services.rendering_control.as_ref())
                .await
                .map_err(|error| {
                    device_error(CastErrorCodeDto::CommandFailed, &error, Some(&session.device_id))
                })
        })
    }

    fn rollback_load<'a>(
        &'a self,
        session: &'a CastAdapterSession,
    ) -> BoxFuture<'a, Result<(), CastErrorDto>> {
        Box::pin(async move {
            self.cleanup_session(session, true).await;
            Ok(())
        })
    }

    fn disconnect<'a>(
        &'a self,
        session: &'a CastAdapterSession,
    ) -> BoxFuture<'a, Result<(), CastErrorDto>> {
        Box::pin(async move {
            self.cleanup_session(session, false).await;
            Ok(())
        })
    }
}

fn session_closed(session: &CastAdapterSession) -> CastErrorDto {
    device_error(
        CastErrorCodeDto::DeviceDisconnected,
        "DLNA receiver session is no longer active",
        Some(&session.device_id),
    )
}

async fn discover_renderer(
    client: &reqwest::Client,
    response: ssdp::SsdpResponse,
) -> Result<DiscoveredRenderer, String> {
    if !ssdp::response_matches_target(&response, DLNA_RENDERER_TARGET) {
        return Err("SSDP response is not a MediaRenderer".to_string());
    }
    let location = response
        .location
        .as_deref()
        .ok_or_else(|| "missing LOCATION header".to_string())?;
    let location = Url::parse(location).map_err(|_| "invalid LOCATION URL".to_string())?;
    let address = location_ipv4_for_response(&location, response.source.ip())?;
    let body = client
        .get(location.clone())
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|_| "device description request failed".to_string())?
        .text()
        .await
        .map_err(|_| "device description response could not be read".to_string())?;
    let mut description = parse_renderer_description(&location, &body)?;
    populate_service_actions(client, &mut description.services).await;
    let id = description
        .udn
        .clone()
        .or_else(|| response.usn.as_deref().and_then(udn_from_usn).map(str::to_string))
        .ok_or_else(|| "device description has no UDN".to_string())?;

    Ok(DiscoveredRenderer {
        device: CastDeviceDto {
            id,
            protocol: CastProtocolDto::Dlna,
            name: description.name.clone().unwrap_or_else(|| "DLNA Renderer".to_string()),
            model_name: description.model_name.clone(),
            address: address.to_string(),
            capabilities: description.services.capabilities(),
            last_seen_at: unix_time_secs(),
        },
        description,
    })
}

async fn populate_service_actions(client: &reqwest::Client, services: &mut RendererServices) {
    let (av_transport_actions, rendering_control_actions) = tokio::join!(
        fetch_service_actions(client, services.av_transport.as_ref()),
        fetch_service_actions(client, services.rendering_control.as_ref()),
    );
    if let Some(service) = services.av_transport.as_mut() {
        service.actions = av_transport_actions;
    }
    if let Some(service) = services.rendering_control.as_mut() {
        service.actions = rendering_control_actions;
    }
}

async fn fetch_service_actions(
    client: &reqwest::Client,
    service: Option<&DlnaService>,
) -> Option<HashSet<String>> {
    let service = service?;
    let scpd_url = service.scpd_url.as_ref()?;
    let body = match client
        .get(scpd_url.clone())
        .send()
        .await
        .and_then(|response| response.error_for_status())
    {
        Ok(response) => match response.text().await {
            Ok(body) => body,
            Err(_) => {
                log::debug!("DLNA SCPD response could not be read for {}", service.service_type);
                return None;
            }
        },
        Err(_) => {
            log::debug!("DLNA SCPD request failed for {}", service.service_type);
            return None;
        }
    };
    match parse_scpd_actions(&body) {
        Ok(actions) => Some(actions),
        Err(error) => {
            log::debug!("DLNA SCPD action list unavailable for {}: {error}", service.service_type);
            None
        }
    }
}

struct DiscoveredRenderer {
    device: CastDeviceDto,
    description: RendererDescription,
}

#[derive(Clone)]
struct RendererDescription {
    udn: Option<String>,
    name: Option<String>,
    model_name: Option<String>,
    services: RendererServices,
    sink_protocols: Option<SinkProtocolInfo>,
}

#[derive(Clone, Default)]
struct RendererServices {
    av_transport: Option<DlnaService>,
    rendering_control: Option<DlnaService>,
    connection_manager: Option<DlnaService>,
}

impl RendererServices {
    fn capabilities(&self) -> CastCapabilitiesDto {
        CastCapabilitiesDto {
            play: self.av_transport.as_ref().is_some_and(|service| service.supports_action("Play")),
            pause: self.av_transport.as_ref().is_some_and(|service| service.supports_action("Pause")),
            seek: self.av_transport.as_ref().is_some_and(|service| service.supports_action("Seek")),
            stop: self.av_transport.as_ref().is_some_and(|service| service.supports_action("Stop")),
            volume: self
                .rendering_control
                .as_ref()
                .is_some_and(|service| service.supports_action("SetVolume")),
        }
    }
}

#[derive(Clone)]
struct DlnaService {
    service_type: String,
    control_url: Url,
    scpd_url: Option<Url>,
    actions: Option<HashSet<String>>,
}

impl DlnaService {
    fn supports_action(&self, action: &str) -> bool {
        self.actions
            .as_ref()
            .is_some_and(|actions| actions.contains(&action.to_ascii_lowercase()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SinkProtocolInfo {
    entries: Vec<DlnaProtocolInfo>,
}

impl SinkProtocolInfo {
    fn supports_mime_type(&self, mime_type: &str) -> bool {
        let mime_type = mime_type.trim();
        !mime_type.is_empty()
            && self.entries.iter().any(|entry| {
                entry.transport.eq_ignore_ascii_case("http-get")
                    && (entry.content_format == "*"
                    || entry.content_format.eq_ignore_ascii_case(mime_type)
                    )
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DlnaProtocolInfo {
    transport: String,
    network: String,
    content_format: String,
    additional_info: String,
}

async fn get_protocol_info(
    client: &reqwest::Client,
    service: &DlnaService,
) -> Result<Option<SinkProtocolInfo>, String> {
    let body = post_soap(
        client,
        service,
        "GetProtocolInfo",
        build_get_protocol_info_envelope(&service.service_type),
    )
    .await?;
    parse_get_protocol_info_response(&body)
}

async fn set_av_transport_uri(
    client: &reqwest::Client,
    service: &DlnaService,
    media: &CastMediaDescriptor,
) -> Result<(), String> {
    post_soap(
        client,
        service,
        "SetAVTransportURI",
        build_set_av_transport_uri_envelope(&service.service_type, media),
    )
    .await
    .map(|_| ())
}

async fn play(client: &reqwest::Client, service: &DlnaService) -> Result<(), String> {
    post_soap(
        client,
        service,
        "Play",
        build_play_envelope(&service.service_type),
    )
    .await
    .map(|_| ())
}

async fn pause(client: &reqwest::Client, service: &DlnaService) -> Result<(), String> {
    post_soap(
        client,
        service,
        "Pause",
        build_pause_envelope(&service.service_type),
    )
    .await
    .map(|_| ())
}

async fn stop(client: &reqwest::Client, service: &DlnaService) -> Result<(), String> {
    post_soap(
        client,
        service,
        "Stop",
        build_stop_envelope(&service.service_type),
    )
    .await
    .map(|_| ())
}

async fn seek_absolute(
    client: &reqwest::Client,
    service: &DlnaService,
    position: f64,
) -> Result<(), String> {
    let target = format_dlna_rel_time(position)?;
    post_soap(
        client,
        service,
        "Seek",
        build_seek_envelope(&service.service_type, &target),
    )
    .await
    .map(|_| ())
}

async fn wait_for_load_confirmation(
    client: &reqwest::Client,
    av_transport: &DlnaService,
    guard: CastLoadGuard<'_>,
) -> Result<CastPhaseDto, String> {
    let deadline = Instant::now() + LOAD_CONFIRM_TIMEOUT;
    loop {
        if !guard.is_current() {
            return Ok(CastPhaseDto::Buffering);
        }
        let result = get_transport_info(client, av_transport).await.map(|transport| transport.phase);
        if !guard.is_current() {
            return Ok(result.unwrap_or(CastPhaseDto::Buffering));
        }
        let last_error = match result {
            Ok(phase @ (CastPhaseDto::Playing | CastPhaseDto::Buffering | CastPhaseDto::Paused)) => return Ok(phase),
            Ok(phase) => format!("receiver reports {phase:?} after media load"),
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            return Err(last_error);
        }
        sleep(LOAD_CONFIRM_INTERVAL).await;
    }
}

async fn read_receiver_status(
    client: &reqwest::Client,
    av_transport: &DlnaService,
    rendering_control: Option<&DlnaService>,
    expected_url: Option<&Url>,
) -> Result<(CastReceiverStatus, Option<Url>), String> {
    let mut transport = get_transport_info(client, av_transport).await?;
    let mut phase_observed_at = std::time::Instant::now();
    let mut position_info = read_position_info(client, av_transport).await;
    let position_observed_at = std::time::Instant::now();
    // A renderer can reach EOF between the requests and report a reset position
    // alongside the earlier PLAYING phase. Recheck transport before publishing it.
    if transport.phase == CastPhaseDto::Playing && position_info.position == Some(0.0) {
        match get_transport_info(client, av_transport).await {
            Ok(mut rechecked) => {
                rechecked.error |= transport.error;
                transport = rechecked;
                phase_observed_at = std::time::Instant::now();
            }
            Err(error) => {
                log::debug!("DLNA transport recheck unavailable: {error}");
                position_info.position = None;
                position_info.end_of_media = false;
            }
        }
    }
    let observed_at = if transport.phase == CastPhaseDto::Playing {
        position_observed_at
    } else {
        phase_observed_at
    };
    if !transport.error && (transport.stopped || transport.phase == CastPhaseDto::Playing) {
        position_info.corroborate_end_media_uri(client, av_transport, expected_url).await;
    }
    let volume = match rendering_control {
        Some(service) => match get_volume(client, service).await {
            Ok(volume) => volume,
            Err(error) => {
                log::debug!("DLNA GetVolume unavailable: {error}");
                None
            }
        },
        None => None,
    };
    let status = position_info.receiver_status(transport, expected_url, volume, observed_at);
    Ok((status, position_info.media_url.or(position_info.current_uri)))
}

async fn read_position_info(client: &reqwest::Client, av_transport: &DlnaService) -> DlnaPositionInfo {
    match get_position_info(client, av_transport).await {
        Ok(status) => status,
        Err(error) => {
            log::debug!("DLNA GetPositionInfo unavailable: {error}");
            DlnaPositionInfo::unavailable()
        }
    }
}

async fn get_transport_info(
    client: &reqwest::Client,
    service: &DlnaService,
) -> Result<DlnaTransportInfo, String> {
    let body = post_soap(
        client,
        service,
        "GetTransportInfo",
        build_get_transport_info_envelope(&service.service_type),
    )
    .await?;
    parse_get_transport_info_response(&body)
}

async fn get_position_info(
    client: &reqwest::Client,
    service: &DlnaService,
) -> Result<DlnaPositionInfo, String> {
    let body = post_soap(
        client,
        service,
        "GetPositionInfo",
        build_get_position_info_envelope(&service.service_type),
    )
    .await?;
    parse_get_position_info_response(&body)
}

async fn get_current_uri(client: &reqwest::Client, service: &DlnaService) -> Result<Option<Url>, String> {
    let body = post_soap(
        client,
        service,
        "GetMediaInfo",
        build_get_media_info_envelope(&service.service_type),
    )
    .await?;
    let document = Document::parse(&body).map_err(|_| "invalid DLNA SOAP response XML".to_string())?;
    Ok(soap_response_value(&document, "CurrentURI").and_then(|uri| Url::parse(uri).ok()))
}

async fn read_cleanup_media_uri(client: &reqwest::Client, service: &DlnaService) -> Option<Url> {
    match get_position_info(client, service).await {
        Ok(position) if position.track_uri_present => position.media_url,
        _ => get_current_uri(client, service).await.ok().flatten(),
    }
}

async fn get_volume(client: &reqwest::Client, service: &DlnaService) -> Result<Option<f64>, String> {
    let body = post_soap(
        client,
        service,
        "GetVolume",
        build_get_volume_envelope(&service.service_type),
    )
    .await?;
    parse_get_volume_response(&body)
}

async fn set_volume(
    client: &reqwest::Client,
    service: &DlnaService,
    volume: f64,
) -> Result<f64, String> {
    if !volume.is_finite() {
        return Err("DLNA volume must be finite".to_string());
    }
    let volume = volume.clamp(0.0, 100.0).round();
    post_soap(
        client,
        service,
        "SetVolume",
        build_set_volume_envelope(&service.service_type, volume as u8),
    )
    .await
    .map(|_| volume)
}

async fn post_soap(
    client: &reqwest::Client,
    service: &DlnaService,
    action: &str,
    envelope: String,
) -> Result<String, String> {
    let response = client
        .post(service.control_url.clone())
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPAction", format!("\"{}#{action}\"", service.service_type))
        .body(envelope)
        .send()
        .await
        .map_err(|_| format!("{action} request failed"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|_| format!("{action} response could not be read"))?;
    if let Some(fault) = parse_soap_fault(&body) {
        return Err(format!("{action} failed: {fault}"));
    }
    if !status.is_success() {
        return Err(format!("{action} was rejected (HTTP {})", status.as_u16()));
    }
    Ok(body)
}

fn control_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(CONTROL_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "DLNA control client could not be created".to_string())
}

fn build_get_protocol_info_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:GetProtocolInfo xmlns:u="{service_type}" />
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_get_transport_info_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:GetTransportInfo xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
    </u:GetTransportInfo>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_get_position_info_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:GetPositionInfo xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
    </u:GetPositionInfo>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_get_media_info_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:GetMediaInfo xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
    </u:GetMediaInfo>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_get_volume_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:GetVolume xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
      <Channel>Master</Channel>
    </u:GetVolume>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_set_volume_envelope(service_type: &str, volume: u8) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:SetVolume xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
      <Channel>Master</Channel>
      <DesiredVolume>{volume}</DesiredVolume>
    </u:SetVolume>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_set_av_transport_uri_envelope(
    service_type: &str,
    media: &CastMediaDescriptor,
) -> String {
    let mime_type = media.mime_type.as_deref().unwrap_or("application/octet-stream");
    let didl = build_didl_lite(media, mime_type);
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:SetAVTransportURI xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
      <CurrentURI>{}</CurrentURI>
      <CurrentURIMetaData>{}</CurrentURIMetaData>
    </u:SetAVTransportURI>
  </s:Body>
</s:Envelope>"#,
        xml_escape(&media.url),
        xml_escape(&didl),
    )
}

fn build_play_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Play xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
      <Speed>1</Speed>
    </u:Play>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_pause_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Pause xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
    </u:Pause>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_stop_envelope(service_type: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Stop xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
    </u:Stop>
  </s:Body>
</s:Envelope>"#,
    )
}

fn build_seek_envelope(service_type: &str, target: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Seek xmlns:u="{service_type}">
      <InstanceID>0</InstanceID>
      <Unit>REL_TIME</Unit>
      <Target>{}</Target>
    </u:Seek>
  </s:Body>
</s:Envelope>"#,
        xml_escape(target),
    )
}

fn format_dlna_rel_time(position: f64) -> Result<String, String> {
    if !position.is_finite() || position < 0.0 {
        return Err("DLNA seek position must be a non-negative finite number".to_string());
    }
    let seconds = position.floor() as u64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    Ok(format!("{hours:02}:{minutes:02}:{seconds:02}"))
}

fn build_didl_lite(media: &CastMediaDescriptor, mime_type: &str) -> String {
    let title = media.title.as_deref().unwrap_or("Soia media");
    // A progressive MPEG-TS response intentionally has no Content-Length. Put the known source
    // duration in DIDL-Lite so renderers can show a timeline without inferring it from the HTTP
    // entity body.
    let duration_attribute = media
        .duration
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .and_then(|duration| format_dlna_rel_time(duration).ok())
        .map(|duration| format!(r#" duration="{duration}""#))
        .unwrap_or_default();
    format!(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/"><item id="0" parentID="0" restricted="1"><dc:title>{}</dc:title><upnp:class>object.item.videoItem</upnp:class><res protocolInfo="http-get:*:{}:*"{}>{}</res></item></DIDL-Lite>"#,
        xml_escape(title),
        xml_escape(mime_type),
        duration_attribute,
        xml_escape(&media.url),
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn parse_get_protocol_info_response(xml: &str) -> Result<Option<SinkProtocolInfo>, String> {
    let document = Document::parse(xml).map_err(|_| "invalid GetProtocolInfo response XML".to_string())?;
    let sink = document
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case("Sink"))
        .and_then(|node| node.text())
        .unwrap_or_default();
    let entries = parse_protocol_info_list(sink);
    if entries.is_empty() {
        Ok(None)
    } else {
        Ok(Some(SinkProtocolInfo { entries }))
    }
}

struct DlnaTransportInfo {
    phase: CastPhaseDto,
    paused_recording: bool,
    stopped: bool,
    error: bool,
}

fn parse_get_transport_info_response(xml: &str) -> Result<DlnaTransportInfo, String> {
    let document = Document::parse(xml).map_err(|_| "invalid DLNA SOAP response XML".to_string())?;
    let state = soap_response_value(&document, "CurrentTransportState")
        .ok_or_else(|| "DLNA SOAP response has no CurrentTransportState".to_string())?;
    let stopped = state.eq_ignore_ascii_case("STOPPED");
    let paused_recording = state.eq_ignore_ascii_case("PAUSED_RECORDING");
    let phase = if state.eq_ignore_ascii_case("PLAYING") {
        CastPhaseDto::Playing
    } else if state.eq_ignore_ascii_case("PAUSED_PLAYBACK") || paused_recording {
        CastPhaseDto::Paused
    } else if state.eq_ignore_ascii_case("TRANSITIONING") {
        CastPhaseDto::Buffering
    } else if stopped || state.eq_ignore_ascii_case("NO_MEDIA_PRESENT") {
        CastPhaseDto::Stopped
    } else {
        return Err(format!("unknown DLNA transport state: {state}"));
    };
    let error = soap_response_value(&document, "CurrentTransportStatus")
        .is_some_and(|value| value.eq_ignore_ascii_case("ERROR_OCCURRED"));
    Ok(DlnaTransportInfo { phase, paused_recording, stopped, error })
}

#[derive(Default)]
struct DlnaPositionInfo {
    position: Option<f64>,
    duration: Option<f64>,
    media_url: Option<Url>,
    track_uri_present: bool,
    end_of_media: bool,
    current_uri: Option<Url>,
    identity_unavailable: bool,
    unavailable: bool,
}

fn replaced_media_status() -> CastReceiverStatus {
    CastReceiverStatus {
        phase: CastPhaseDto::Stopped,
        position: None,
        duration: None,
        observed_at: Some(std::time::Instant::now()),
        volume: None,
        muted: None,
        seekable: false,
        ended_naturally: false,
        media_replaced: true,
        dlna_media_status: DlnaMediaStatus::Unconfirmed,
    }
}

impl DlnaPositionInfo {
    fn unavailable() -> Self {
        Self { unavailable: true, ..Self::default() }
    }

    async fn corroborate_end_media_uri(
        &mut self,
        client: &reqwest::Client,
        service: &DlnaService,
        expected_url: Option<&Url>,
    ) {
        if self.end_of_media && !self.track_uri_present && expected_url.is_some() {
            match get_current_uri(client, service).await {
                Ok(uri) => self.current_uri = uri,
                Err(_) => self.identity_unavailable = true,
            }
        }
    }

    fn reported_media_url(&self) -> Option<&Url> {
        self.media_url.as_ref().or(self.current_uri.as_ref())
    }

    fn receiver_status(
        &self,
        transport: DlnaTransportInfo,
        expected_url: Option<&Url>,
        volume: Option<f64>,
        observed_at: std::time::Instant,
    ) -> CastReceiverStatus {
        let phase = transport.phase;
        let current_media = expected_url.is_some_and(|url| self.media_url.as_ref() == Some(url));
        // A renderer may clear TrackURI at EOF. Require a fresh CurrentURI in that case.
        let current_transport_uri = !self.track_uri_present
            && expected_url.is_some_and(|url| self.current_uri.as_ref() == Some(url))
            && (transport.stopped || phase == CastPhaseDto::Playing);
        let dlna_media_status = if transport.error {
            DlnaMediaStatus::TransportError
        } else if self.unavailable {
            DlnaMediaStatus::PositionUnavailable
        } else if self.end_of_media && matches!(phase, CastPhaseDto::Playing | CastPhaseDto::Stopped) {
            if current_media || current_transport_uri {
                DlnaMediaStatus::EndOfMedia
            } else if self.identity_unavailable {
                DlnaMediaStatus::MediaIdentityUnavailable
            } else {
                DlnaMediaStatus::UnconfirmedEndOfMedia
            }
        } else if current_media && !transport.paused_recording {
            DlnaMediaStatus::CurrentMedia
        } else {
            DlnaMediaStatus::Unconfirmed
        };
        let ended_naturally = !matches!(
            dlna_media_status,
            DlnaMediaStatus::TransportError
                | DlnaMediaStatus::UnconfirmedEndOfMedia
                | DlnaMediaStatus::MediaIdentityUnavailable
        )
            && phase == CastPhaseDto::Stopped
            && self.position.zip(self.duration).is_some_and(|(position, duration)| {
                duration > 0.0 && position >= duration
            });
        CastReceiverStatus {
            phase,
            position: self.position,
            duration: self.duration,
            observed_at: Some(observed_at),
            volume,
            muted: None,
            seekable: is_seekable_position(self.position, self.duration),
            ended_naturally,
            media_replaced: false,
            dlna_media_status,
        }
    }
}

fn parse_get_position_info_response(xml: &str) -> Result<DlnaPositionInfo, String> {
    let document = Document::parse(xml).map_err(|_| "invalid DLNA SOAP response XML".to_string())?;
    let track_uri = soap_response_value(&document, "TrackURI");
    Ok(DlnaPositionInfo {
        // A stopped renderer can explicitly decline to report progress. Do not
        // infer an EOF from the preceding poll's near-end position in that case.
        unavailable: soap_response_value(&document, "RelTime") == Some("NOT_IMPLEMENTED")
            && soap_response_value(&document, "AbsTime") == Some("NOT_IMPLEMENTED"),
        position: soap_response_value(&document, "RelTime").and_then(parse_dlna_rel_time),
        duration: soap_response_value(&document, "TrackDuration").and_then(parse_dlna_rel_time),
        media_url: track_uri.and_then(|value| Url::parse(value).ok()),
        track_uri_present: track_uri.is_some(),
        end_of_media: soap_response_value(&document, "AbsTime")
            .is_some_and(|value| value.eq_ignore_ascii_case("END_OF_MEDIA")),
        ..DlnaPositionInfo::default()
    })
}

fn parse_get_volume_response(xml: &str) -> Result<Option<f64>, String> {
    let value = soap_response_text(xml, "CurrentVolume")?;
    Ok(value
        .parse::<f64>()
        .ok()
        .filter(|volume| volume.is_finite())
        .map(|volume| volume.clamp(0.0, 100.0)))
}

fn soap_response_text(xml: &str, name: &str) -> Result<String, String> {
    let document = Document::parse(xml).map_err(|_| "invalid DLNA SOAP response XML".to_string())?;
    soap_response_value(&document, name)
        .map(str::to_owned)
        .ok_or_else(|| format!("DLNA SOAP response has no {name}"))
}

fn soap_response_value<'a>(document: &'a Document<'_>, name: &str) -> Option<&'a str> {
    document.descendants()
        .find(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case(name))
        .and_then(|node| node.text())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn parse_soap_fault(xml: &str) -> Option<String> {
    let document = Document::parse(xml).ok()?;
    let fault = document
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case("Fault"))?;
    let fault_string = descendant_text(fault, "faultstring");
    let error_code = descendant_text(fault, "errorCode");
    let error_description = descendant_text(fault, "errorDescription");
    match (error_code, error_description, fault_string) {
        (Some(code), Some(description), _) => Some(format!("UPnP error {code}: {description}")),
        (Some(code), None, Some(message)) => Some(format!("UPnP error {code}: {message}")),
        (Some(code), None, None) => Some(format!("UPnP error {code}")),
        (None, _, Some(message)) => Some(message),
        (None, Some(description), None) => Some(description),
        (None, None, None) => Some("receiver returned a SOAP fault".to_string()),
    }
}

fn descendant_text(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.descendants()
        .find(|child| child.is_element() && child.tag_name().name().eq_ignore_ascii_case(name))
        .and_then(|child| child.text())
        .map(safe_soap_text)
        .filter(|value| !value.is_empty())
}

fn safe_soap_text(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len().min(160));
    let mut pending_space = false;
    for character in value.trim().chars() {
        if character.is_control() || character.is_whitespace() {
            pending_space = !normalized.is_empty();
            continue;
        }
        if pending_space {
            normalized.push(' ');
            pending_space = false;
        }
        normalized.push(character);
    }
    let mut redacted = String::with_capacity(normalized.len().min(160));
    for token in normalized.split(' ') {
        let token = redact_soap_token(token);
        if !redacted.is_empty() {
            redacted.push(' ');
        }
        if redacted.chars().count() + token.chars().count() > 160 {
            redacted.push('…');
            break;
        }
        redacted.push_str(&token);
    }
    redacted
}

fn redact_soap_token(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    let looks_like_url = lower.contains("://") || lower.starts_with("www.") || lower.contains('@');
    let has_sensitive_value = [
        "token=",
        "password=",
        "passwd=",
        "authorization=",
        "cookie=",
        "session=",
        "signature=",
        "sig=",
        "key=",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    if looks_like_url || has_sensitive_value {
        "[redacted]".to_string()
    } else {
        token.to_string()
    }
}

fn parse_dlna_rel_time(value: &str) -> Option<f64> {
    let mut fields = value.trim().split(':');
    let hours = fields.next()?.parse::<f64>().ok()?;
    let minutes = fields.next()?.parse::<f64>().ok()?;
    let seconds = fields.next()?.parse::<f64>().ok()?;
    if fields.next().is_some()
        || !hours.is_finite()
        || !minutes.is_finite()
        || !seconds.is_finite()
        || hours < 0.0
        || !(0.0..60.0).contains(&minutes)
        || !(0.0..60.0).contains(&seconds)
    {
        return None;
    }
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

fn parse_protocol_info_list(value: &str) -> Vec<DlnaProtocolInfo> {
    value
        .split(',')
        .filter_map(|entry| {
            let mut fields = entry.trim().splitn(4, ':');
            let transport = fields.next()?.trim();
            let network = fields.next()?.trim();
            let content_format = fields.next()?.trim();
            let additional_info = fields.next()?.trim();
            if transport.is_empty() || content_format.is_empty() {
                return None;
            }
            Some(DlnaProtocolInfo {
                transport: transport.to_string(),
                network: network.to_string(),
                content_format: content_format.to_string(),
                additional_info: additional_info.to_string(),
            })
        })
        .collect()
}

fn parse_renderer_description(
    description_url: &Url,
    xml: &str,
) -> Result<RendererDescription, String> {
    let document = Document::parse(xml).map_err(|_| "invalid device description XML".to_string())?;
    let device = document
        .descendants()
        .find(|node| {
            node.is_element()
                && node.tag_name().name().eq_ignore_ascii_case("device")
                && child_text(*node, "deviceType")
                    .is_some_and(|device_type| device_type.eq_ignore_ascii_case(DLNA_RENDERER_TARGET))
        })
        .ok_or_else(|| "description is not a DLNA MediaRenderer".to_string())?;
    Ok(RendererDescription {
        udn: child_text(device, "UDN"),
        name: child_text(device, "friendlyName"),
        model_name: child_text(device, "modelName"),
        services: parse_renderer_services(device, description_url)?,
        sink_protocols: None,
    })
}

fn parse_renderer_services(
    device: roxmltree::Node<'_, '_>,
    description_url: &Url,
) -> Result<RendererServices, String> {
    let mut services = RendererServices::default();
    for service in device.descendants().filter(|node| {
        node.is_element() && node.tag_name().name().eq_ignore_ascii_case("service")
    }) {
        let Some(service_type) = child_text(service, "serviceType") else {
            continue;
        };
        let Some(kind) = service_kind(&service_type) else {
            continue;
        };
        let Some(control_url) = child_text(service, "controlURL") else {
            continue;
        };
        let control_url = resolve_control_url(description_url, &control_url)?;
        let scpd_url = child_text(service, "SCPDURL")
            .map(|scpd_url| resolve_control_url(description_url, &scpd_url))
            .transpose()?;
        let service = DlnaService {
            service_type,
            control_url,
            scpd_url,
            actions: None,
        };
        match kind {
            DlnaServiceKind::AvTransport => services.av_transport = Some(service),
            DlnaServiceKind::RenderingControl => services.rendering_control = Some(service),
            DlnaServiceKind::ConnectionManager => services.connection_manager = Some(service),
        }
    }
    Ok(services)
}

enum DlnaServiceKind {
    AvTransport,
    RenderingControl,
    ConnectionManager,
}

fn service_kind(service_type: &str) -> Option<DlnaServiceKind> {
    let service_name = service_type.split(':').nth(3)?;
    if service_name.eq_ignore_ascii_case("AVTransport") {
        return Some(DlnaServiceKind::AvTransport);
    }
    if service_name.eq_ignore_ascii_case("RenderingControl") {
        return Some(DlnaServiceKind::RenderingControl);
    }
    if service_name.eq_ignore_ascii_case("ConnectionManager") {
        return Some(DlnaServiceKind::ConnectionManager);
    }
    None
}

fn resolve_control_url(description_url: &Url, value: &str) -> Result<Url, String> {
    let control_url = description_url
        .join(value.trim())
        .map_err(|_| "invalid service control URL".to_string())?;
    if !matches!(control_url.scheme(), "http" | "https")
        || !control_url.username().is_empty()
        || control_url.password().is_some()
    {
        return Err("service control URL must be an unauthenticated HTTP URL".to_string());
    }
    if control_url.host_str() != description_url.host_str() {
        return Err("service control URL host does not match the renderer".to_string());
    }
    Ok(control_url)
}

fn child_text(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name().eq_ignore_ascii_case(name))
        .and_then(|child| child.text())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn parse_scpd_actions(xml: &str) -> Result<HashSet<String>, String> {
    let document = Document::parse(xml).map_err(|_| "invalid DLNA SCPD XML".to_string())?;
    let action_list = document
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case("actionList"))
        .ok_or_else(|| "DLNA SCPD has no actionList".to_string())?;
    Ok(action_list
        .children()
        .filter(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case("action"))
        .filter_map(|action| child_text(action, "name"))
        .map(|name| name.to_ascii_lowercase())
        .collect())
}

fn location_ipv4_for_response(location: &Url, source: IpAddr) -> Result<Ipv4Addr, String> {
    if !matches!(location.scheme(), "http" | "https") || !location.username().is_empty() || location.password().is_some() {
        return Err("LOCATION must be an unauthenticated HTTP URL".to_string());
    }
    let source = match source {
        IpAddr::V4(address) => address,
        IpAddr::V6(_) => return Err("renderer response did not use IPv4".to_string()),
    };
    let location_address = location
        .host_str()
        .and_then(|host| host.parse::<Ipv4Addr>().ok())
        .ok_or_else(|| "LOCATION host is not an IPv4 address".to_string())?;
    if location_address != source {
        return Err("LOCATION host does not match the SSDP responder".to_string());
    }
    Ok(location_address)
}

fn udn_from_usn(usn: &str) -> Option<&str> {
    usn.split("::").next().map(str::trim).filter(|value| !value.is_empty())
}

fn unix_time_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn is_seekable_position(position: Option<f64>, duration: Option<f64>) -> bool {
    position.is_some()
        && duration.is_some_and(|duration| duration.is_finite() && duration > 0.0)
}

fn discovery_error(message: &str) -> CastErrorDto {
    device_error(
        CastErrorCodeDto::DiscoveryFailed,
        &format!("DLNA discovery failed: {message}"),
        None,
    )
}

fn device_error(code: CastErrorCodeDto, message: &str, device_id: Option<&str>) -> CastErrorDto {
    CastErrorDto {
        code,
        message: message.to_string(),
        device_id: device_id.map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_get_media_info_envelope, build_get_position_info_envelope, build_get_protocol_info_envelope,
        build_get_transport_info_envelope, build_get_volume_envelope, build_pause_envelope,
        build_play_envelope, build_seek_envelope, build_set_av_transport_uri_envelope,
        build_set_volume_envelope, build_stop_envelope, format_dlna_rel_time,
        is_seekable_position,
        location_ipv4_for_response, parse_get_position_info_response,
        parse_get_protocol_info_response, parse_get_transport_info_response,
        parse_get_volume_response, parse_renderer_description, parse_scpd_actions,
        parse_soap_fault, read_receiver_status, udn_from_usn, DlnaService, RendererServices,
    };
    use crate::casting::{CastAdapterSession, CastMediaDescriptor};
    use std::net::{IpAddr, Ipv4Addr};
    use url::Url;

    async fn serve_test_renderer(router: axum::Router) -> (DlnaService, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let av_transport = DlnaService {
            service_type: "urn:schemas-upnp-org:service:AVTransport:1".to_string(),
            control_url: Url::parse(&format!("http://{}/control", listener.local_addr().unwrap())).unwrap(),
            scpd_url: None,
            actions: None,
        };
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (av_transport, server)
    }

    fn test_device() -> soia_protocol::CastDeviceDto {
        soia_protocol::CastDeviceDto {
            id: "uuid:renderer".into(),
            protocol: soia_protocol::CastProtocolDto::Dlna,
            name: "Renderer".into(),
            model_name: None,
            address: Ipv4Addr::LOCALHOST.to_string(),
            capabilities: Default::default(),
            last_seen_at: 0,
        }
    }

    async fn load_test_renderer(av_transport: DlnaService) -> (super::DlnaRendererAdapter, CastAdapterSession, CastMediaDescriptor) {
        use crate::casting::CastProtocolAdapter;

        let adapter = super::DlnaRendererAdapter::new();
        let device = test_device();
        adapter.descriptions.lock().unwrap().insert(device.id.clone(), super::RendererDescription {
            udn: Some(device.id.clone()),
            name: None,
            model_name: None,
            services: RendererServices { av_transport: Some(av_transport), ..Default::default() },
            sink_protocols: None,
        });
        let session = adapter.connect(&device).await.unwrap();
        let media = CastMediaDescriptor {
            url: "http://127.0.0.1/media".into(),
            title: None,
            mime_type: Some("video/mp4".into()),
            duration: None,
            position: 0.0,
        };
        (adapter, session, media)
    }

    #[tokio::test]
    async fn discovery_refresh_cannot_remove_or_redirect_a_connected_renderer() {
        use axum::{http::HeaderMap, routing::post, Router};
        use crate::casting::{CastLoadGuard, CastProtocolAdapter, CastProtocolCommand};
        use soia_protocol::CastErrorCodeDto;
        use std::sync::{Arc, Mutex};

        let actions = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new().route("/control", post({
            let actions = Arc::clone(&actions);
            move |headers: HeaderMap| {
                let actions = Arc::clone(&actions);
                async move {
                    let action = headers["soapaction"].to_str().unwrap()
                        .split_once('#').unwrap().1.trim_end_matches('"');
                    actions.lock().unwrap().push(action.to_string());
                    match action {
                        "GetTransportInfo" => "<Response><CurrentTransportState>PLAYING</CurrentTransportState></Response>",
                        "GetPositionInfo" => "<Response><RelTime>00:00:28</RelTime><TrackURI>http://127.0.0.1/media</TrackURI></Response>",
                        _ => "<Response/>",
                    }
                }
            }
        }));
        let (av_transport, server) = serve_test_renderer(router).await;
        let (adapter, session, media) = load_test_renderer(av_transport).await;
        let mut device = test_device();

        // A scan can finish after connect but before the first load or poll.
        let mut rediscovered = adapter.descriptions.lock().unwrap().remove(&device.id).unwrap();
        assert_eq!(adapter.connect(&device).await.unwrap_err().code, CastErrorCodeDto::ConnectionFailed);
        assert!(adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().is_some());
        assert_eq!(adapter.status(&session).await.unwrap().position, Some(28.0));

        // Only a new connection may follow the same UDN to a different endpoint.
        let mut new_control = rediscovered.services.av_transport.as_ref().unwrap().control_url.clone();
        new_control.set_path("/moved");
        rediscovered.services.av_transport.as_mut().unwrap().control_url = new_control.clone();
        adapter.descriptions.lock().unwrap().insert(device.id.clone(), rediscovered);
        device.address = "192.0.2.2".into();
        assert_eq!(adapter.connect(&device).await.unwrap_err().code, CastErrorCodeDto::ConnectionFailed);
        assert_eq!(adapter.command(&session, CastProtocolCommand::Play).await.unwrap().position, Some(28.0));
        let next = CastMediaDescriptor { url: "http://127.0.0.1/next".into(), ..media };
        assert!(adapter.load(&session, &next, CastLoadGuard::UNGUARDED).await.unwrap().is_some());
        adapter.disconnect(&session).await.unwrap();
        assert_eq!(adapter.status(&session).await.unwrap_err().code, CastErrorCodeDto::DeviceDisconnected);

        device.address = Ipv4Addr::LOCALHOST.to_string();
        let fresh = adapter.connect(&device).await.unwrap();
        assert_eq!(adapter.description_for(&fresh).unwrap().services.av_transport.unwrap().control_url, new_control);
        adapter.disconnect(&fresh).await.unwrap();
        assert!(adapter.sessions.lock().unwrap().is_empty());
        assert_eq!(*actions.lock().unwrap(), [
            "SetAVTransportURI", "Play", "GetTransportInfo", "GetTransportInfo", "GetPositionInfo",
            "Play", "GetTransportInfo", "GetPositionInfo", "SetAVTransportURI", "Play", "GetTransportInfo", "Stop",
        ]);
        server.abort();
    }

    #[test]
    fn parses_a_renderer_description_without_accepting_a_media_server() {
        let description_url = Url::parse("http://192.0.2.20:25826/description.xml").unwrap();
        let renderer = parse_renderer_description(
            &description_url,
            include_str!("../fixtures/dlna_renderer/description.xml"),
        )
        .unwrap();
        assert_eq!(renderer.udn.as_deref(), Some("uuid:00000000-0000-0000-0000-000000000000"));
        assert_eq!(renderer.name.as_deref(), Some("Redacted DLNA Renderer"));
        assert_eq!(renderer.model_name.as_deref(), Some("Linux UPnP MediaRenderer"));
        assert_eq!(
            renderer
                .services
                .av_transport
                .as_ref()
                .map(|service| service.control_url.as_str()),
            Some("http://192.0.2.20:25826/upnp/service/AVTransport/Control"),
        );
        assert_eq!(
            renderer
                .services
                .av_transport
                .as_ref()
                .and_then(|service| service.scpd_url.as_ref())
                .map(Url::as_str),
            Some("http://192.0.2.20:25826/upnp/service/AVTransport/desc.xml"),
        );
        assert_eq!(
            renderer
                .services
                .rendering_control
                .as_ref()
                .map(|service| service.control_url.as_str()),
            Some("http://192.0.2.20:25826/upnp/service/RenderingControl/Control"),
        );
        assert_eq!(
            renderer
                .services
                .connection_manager
                .as_ref()
                .map(|service| service.control_url.as_str()),
            Some("http://192.0.2.20:25826/upnp/service/ConnectionManager/Control"),
        );

        let server = r#"<root><device><deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType></device></root>"#;
        assert!(parse_renderer_description(&description_url, server).is_err());
    }

    #[test]
    fn resolves_relative_control_urls_against_the_description_url() {
        let description_url = Url::parse("http://192.0.2.20:25826/upnp/description.xml").unwrap();
        let xml = r#"
            <root><device>
              <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
              <serviceList><service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                <controlURL>control/avtransport</controlURL>
              </service></serviceList>
            </device></root>
        "#;
        let renderer = parse_renderer_description(&description_url, xml).unwrap();

        assert_eq!(
            renderer
                .services
                .av_transport
                .as_ref()
                .map(|service| service.control_url.as_str()),
            Some("http://192.0.2.20:25826/upnp/control/avtransport"),
        );
    }

    #[test]
    fn ignores_unrelated_services_with_an_invalid_control_url() {
        let description_url = Url::parse("http://192.0.2.20:25826/description.xml").unwrap();
        let xml = r#"
            <root><device>
              <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
              <serviceList>
                <service>
                  <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                  <controlURL>/upnp/avtransport</controlURL>
                </service>
                <service>
                  <serviceType>urn:example-org:service:Unrelated:1</serviceType>
                  <controlURL>mailto:invalid@example.test</controlURL>
                </service>
              </serviceList>
            </device></root>
        "#;

        assert!(parse_renderer_description(&description_url, xml).is_ok());
    }

    #[test]
    fn rejects_a_control_url_for_a_different_host() {
        let description_url = Url::parse("http://192.0.2.20:25826/description.xml").unwrap();
        let xml = r#"
            <root><device>
              <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
              <serviceList><service>
                <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
                <controlURL>http://192.0.2.21:1400/control</controlURL>
              </service></serviceList>
            </device></root>
        "#;

        assert!(parse_renderer_description(&description_url, xml).is_err());
    }

    #[test]
    fn requires_an_ipv4_location_from_the_ssdp_responder() {
        let location = Url::parse("http://192.0.2.20:25826/description.xml").unwrap();
        assert_eq!(
            location_ipv4_for_response(&location, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20))).unwrap(),
            Ipv4Addr::new(192, 0, 2, 20),
        );
        assert!(location_ipv4_for_response(&location, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 21))).is_err());
        assert!(location_ipv4_for_response(&Url::parse("https://example.test/description.xml").unwrap(), IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20))).is_err());
    }

    #[test]
    fn extracts_the_udn_from_a_renderer_usn() {
        assert_eq!(
            udn_from_usn("uuid:renderer-1::urn:schemas-upnp-org:device:MediaRenderer:1"),
            Some("uuid:renderer-1"),
        );
    }

    #[test]
    fn renderer_without_control_services_has_no_capabilities() {
        let capabilities = RendererServices::default().capabilities();

        assert!(!capabilities.play);
        assert!(!capabilities.pause);
        assert!(!capabilities.seek);
        assert!(!capabilities.stop);
        assert!(!capabilities.volume);
    }

    #[test]
    fn maps_advertised_scpd_actions_to_shared_capabilities() {
        let av_transport = DlnaService {
            service_type: "urn:schemas-upnp-org:service:AVTransport:1".to_string(),
            control_url: Url::parse("http://192.0.2.20/avtransport").unwrap(),
            scpd_url: Some(Url::parse("http://192.0.2.20/avtransport/scpd.xml").unwrap()),
            actions: Some(
                parse_scpd_actions(include_str!("../fixtures/dlna_renderer/avtransport-scpd.xml"))
                    .unwrap(),
            ),
        };
        let rendering_control = DlnaService {
            service_type: "urn:schemas-upnp-org:service:RenderingControl:1".to_string(),
            control_url: Url::parse("http://192.0.2.20/rendering").unwrap(),
            scpd_url: Some(Url::parse("http://192.0.2.20/rendering/scpd.xml").unwrap()),
            actions: Some(
                parse_scpd_actions(include_str!("../fixtures/dlna_renderer/rendering-control-scpd.xml"))
                    .unwrap(),
            ),
        };
        let capabilities = RendererServices {
            av_transport: Some(av_transport),
            rendering_control: Some(rendering_control),
            connection_manager: None,
        }
        .capabilities();

        assert!(capabilities.play);
        assert!(capabilities.pause);
        assert!(capabilities.seek);
        assert!(capabilities.stop);
        assert!(capabilities.volume);
    }

    #[test]
    fn does_not_advertise_actions_missing_from_scpd() {
        let av_transport = DlnaService {
            service_type: "urn:schemas-upnp-org:service:AVTransport:1".to_string(),
            control_url: Url::parse("http://192.0.2.20/avtransport").unwrap(),
            scpd_url: Some(Url::parse("http://192.0.2.20/avtransport/scpd.xml").unwrap()),
            actions: Some(parse_scpd_actions(
                r#"<scpd><actionList><action><name>Play</name></action></actionList></scpd>"#,
            )
            .unwrap()),
        };
        let rendering_control = DlnaService {
            service_type: "urn:schemas-upnp-org:service:RenderingControl:1".to_string(),
            control_url: Url::parse("http://192.0.2.20/rendering").unwrap(),
            scpd_url: Some(Url::parse("http://192.0.2.20/rendering/scpd.xml").unwrap()),
            actions: Some(parse_scpd_actions(
                r#"<scpd><actionList><action><name>GetVolume</name></action></actionList></scpd>"#,
            )
            .unwrap()),
        };
        let capabilities = RendererServices {
            av_transport: Some(av_transport),
            rendering_control: Some(rendering_control),
            connection_manager: None,
        }
        .capabilities();

        assert!(capabilities.play);
        assert!(!capabilities.pause);
        assert!(!capabilities.seek);
        assert!(!capabilities.stop);
        assert!(!capabilities.volume);
    }

    #[test]
    fn reports_seekable_only_for_a_finite_positive_duration_with_position() {
        assert!(is_seekable_position(Some(0.0), Some(1.0)));
        assert!(!is_seekable_position(None, Some(1.0)));
        assert!(!is_seekable_position(Some(1.0), Some(0.0)));
        assert!(!is_seekable_position(Some(1.0), Some(f64::NAN)));
    }

    #[test]
    fn parses_sink_protocol_info_and_matches_declared_mime_types() {
        let sink_protocols = parse_get_protocol_info_response(include_str!(
            "../fixtures/dlna_renderer/get-protocol-info.xml"
        ))
        .unwrap()
        .expect("fixture declares Sink protocolInfo");

        assert_eq!(sink_protocols.entries.len(), 4);
        assert!(sink_protocols.supports_mime_type("video/mp4"));
        assert!(sink_protocols.supports_mime_type("video/x-matroska"));
        assert!(!sink_protocols.supports_mime_type("video/webm"));
    }

    #[test]
    fn treats_missing_or_empty_sink_protocol_info_as_unknown() {
        let missing_sink = r#"
            <s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
              <s:Body><u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                <Source>http-get:*:video/mp4:*</Source>
              </u:GetProtocolInfoResponse></s:Body>
            </s:Envelope>
        "#;
        let empty_sink = r#"
            <s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
              <s:Body><u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                <Sink>   </Sink>
              </u:GetProtocolInfoResponse></s:Body>
            </s:Envelope>
        "#;

        assert_eq!(parse_get_protocol_info_response(missing_sink).unwrap(), None);
        assert_eq!(parse_get_protocol_info_response(empty_sink).unwrap(), None);
    }

    #[test]
    fn only_http_get_sink_entries_authorize_http_media_delivery() {
        let response = r#"
            <s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
              <s:Body><u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                <Sink>rtsp-rtp-udp:*:video/mp4:*</Sink>
              </u:GetProtocolInfoResponse></s:Body>
            </s:Envelope>
        "#;
        let sink_protocols = parse_get_protocol_info_response(response)
            .unwrap()
            .expect("response declares a Sink protocolInfo");

        assert!(!sink_protocols.supports_mime_type("video/mp4"));
    }

    #[test]
    fn builds_a_get_protocol_info_soap_envelope() {
        let service_type = "urn:schemas-upnp-org:service:ConnectionManager:1";
        let envelope = build_get_protocol_info_envelope(service_type);

        assert!(envelope.contains("<u:GetProtocolInfo"));
        assert!(envelope.contains(service_type));
    }

    #[test]
    fn builds_escaped_didl_lite_for_set_av_transport_uri() {
        let media = CastMediaDescriptor {
            url: "http://192.0.2.1/cast/lease/media?part=one&token=two".to_string(),
            title: Some("A <B> & C".to_string()),
            mime_type: Some("video/mp4".to_string()),
            duration: Some(42.0),
            position: 0.0,
        };
        let envelope = build_set_av_transport_uri_envelope(
            "urn:schemas-upnp-org:service:AVTransport:1",
            &media,
        );
        let soap = roxmltree::Document::parse(&envelope).unwrap();
        let metadata = soap
            .descendants()
            .find(|node| node.tag_name().name() == "CurrentURIMetaData")
            .and_then(|node| node.text())
            .unwrap();
        let didl = roxmltree::Document::parse(metadata).unwrap();

        assert_eq!(
            didl.descendants()
                .find(|node| node.tag_name().name() == "title")
                .and_then(|node| node.text()),
            Some("A <B> & C"),
        );
        assert_eq!(
            didl.descendants()
                .find(|node| node.tag_name().name() == "res")
                .and_then(|node| node.text()),
            Some("http://192.0.2.1/cast/lease/media?part=one&token=two"),
        );
        assert_eq!(
            didl.descendants()
                .find(|node| node.tag_name().name() == "res")
                .and_then(|node| node.attribute("duration")),
            Some("00:00:42"),
        );
        assert!(envelope.contains("SetAVTransportURI"));
        assert!(envelope.contains("http-get:*:video/mp4:*"));
    }

    #[test]
    fn builds_a_play_soap_envelope() {
        let envelope = build_play_envelope("urn:schemas-upnp-org:service:AVTransport:1");

        assert!(envelope.contains("<u:Play"));
        assert!(envelope.contains("<InstanceID>0</InstanceID>"));
        assert!(envelope.contains("<Speed>1</Speed>"));
    }

    #[test]
    fn builds_pause_stop_and_relative_time_seek_envelopes() {
        let service_type = "urn:schemas-upnp-org:service:AVTransport:1";

        assert!(build_pause_envelope(service_type).contains("<u:Pause"));
        assert!(build_stop_envelope(service_type).contains("<u:Stop"));
        let target = format_dlna_rel_time(3723.9).unwrap();
        assert_eq!(target, "01:02:03");
        let seek = build_seek_envelope(service_type, &target);
        assert!(seek.contains("<Unit>REL_TIME</Unit>"));
        assert!(seek.contains("<Target>01:02:03</Target>"));
        assert!(format_dlna_rel_time(-1.0).is_err());
        assert!(format_dlna_rel_time(f64::NAN).is_err());
    }

    #[test]
    fn parses_renderer_transport_position_and_volume_status() {
        assert_eq!(
            parse_get_transport_info_response(include_str!(
                "../fixtures/dlna_renderer/get-transport-info.xml"
            ))
            .unwrap().phase,
            soia_protocol::CastPhaseDto::Stopped,
        );
        let position = parse_get_position_info_response(include_str!(
            "../fixtures/dlna_renderer/get-position-info.xml"
        )).unwrap();
        assert_eq!(position.position, Some(0.0));
        assert_eq!(position.duration, Some(0.0));
        assert_eq!(position.media_url.as_ref().map(Url::as_str), Some("https://redacted.invalid/media"));
        assert_eq!(
            parse_get_volume_response(include_str!("../fixtures/dlna_renderer/get-volume.xml"))
                .unwrap(),
            Some(0.0),
        );
    }

    #[test]
    fn soap_marks_explicit_end_only_for_the_tracked_media() {
        use crate::casting::DlnaMediaStatus;

        let active_url = Url::parse("http://127.0.0.1/current").unwrap();
        let current_uri = "<TrackURI>http://127.0.0.1/current</TrackURI>";
        let foreign_uri = "<TrackURI>http://127.0.0.1/foreign</TrackURI>";
        for (state, reported_uri, corroborated, expected_url, expected_status) in [
            ("PLAYING", current_uri, None, Some(&active_url), DlnaMediaStatus::EndOfMedia),
            ("PAUSED_PLAYBACK", current_uri, None, Some(&active_url), DlnaMediaStatus::CurrentMedia),
            ("PAUSED_RECORDING", current_uri, None, Some(&active_url), DlnaMediaStatus::Unconfirmed),
            ("PLAYING", foreign_uri, None, Some(&active_url), DlnaMediaStatus::UnconfirmedEndOfMedia),
            ("PLAYING", "", None, Some(&active_url), DlnaMediaStatus::UnconfirmedEndOfMedia),
            ("STOPPED", "", None, Some(&active_url), DlnaMediaStatus::UnconfirmedEndOfMedia),
            ("STOPPED", "", Some(&active_url), None, DlnaMediaStatus::UnconfirmedEndOfMedia),
            ("STOPPED", "", Some(&active_url), Some(&active_url), DlnaMediaStatus::EndOfMedia),
            ("PLAYING", "", Some(&active_url), Some(&active_url), DlnaMediaStatus::EndOfMedia),
            ("STOPPED", "<TrackURI>invalid</TrackURI>", None, Some(&active_url), DlnaMediaStatus::UnconfirmedEndOfMedia),
            ("NO_MEDIA_PRESENT", "", Some(&active_url), Some(&active_url), DlnaMediaStatus::UnconfirmedEndOfMedia),
        ] {
            let transport = parse_get_transport_info_response(&format!(
                "<Response><CurrentTransportState>{state}</CurrentTransportState></Response>",
            )).unwrap();
            let phase = transport.phase.clone();
            let mut position = parse_get_position_info_response(&format!(
                "<Response><RelTime>00:00:59</RelTime><TrackDuration>00:01:00</TrackDuration><AbsTime> end_of_media </AbsTime>{reported_uri}</Response>",
            )).unwrap();
            position.current_uri = corroborated.cloned();
            let status = position.receiver_status(transport, expected_url, None, std::time::Instant::now());

            assert_eq!(status.phase, phase);
            assert_eq!(status.dlna_media_status, expected_status, "{state} {reported_uri}");
            assert!(!status.ended_naturally);
        }
    }

    #[test]
    fn soap_transport_error_vetoes_explicit_and_legacy_completion() {
        use crate::casting::DlnaMediaStatus;

        let active_url = Url::parse("http://127.0.0.1/current").unwrap();
        let position = parse_get_position_info_response(
            "<Response><RelTime>00:01:00</RelTime><TrackDuration>00:01:00</TrackDuration><TrackURI>http://127.0.0.1/current</TrackURI><AbsTime>END_OF_MEDIA</AbsTime></Response>",
        ).unwrap();
        let failed = parse_get_transport_info_response(
            "<Response><CurrentTransportState>STOPPED</CurrentTransportState><CurrentTransportStatus> error_occurred </CurrentTransportStatus></Response>",
        ).unwrap();
        let status = position.receiver_status(failed, Some(&active_url), None, std::time::Instant::now());
        assert_eq!(status.dlna_media_status, DlnaMediaStatus::TransportError);
        assert!(!status.ended_naturally);

        let stopped = parse_get_transport_info_response(
            "<Response><CurrentTransportState>STOPPED</CurrentTransportState></Response>",
        ).unwrap();
        let status = position.receiver_status(stopped, Some(&active_url), None, std::time::Instant::now());
        assert_eq!(status.dlna_media_status, DlnaMediaStatus::EndOfMedia);
        assert!(status.ended_naturally);
    }

    #[test]
    fn unconfirmed_end_marker_blocks_legacy_completion_at_duration() {
        use crate::casting::DlnaMediaStatus;

        let active_url = Url::parse("http://127.0.0.1/current").unwrap();
        let stopped = parse_get_transport_info_response(
            "<Response><CurrentTransportState>STOPPED</CurrentTransportState></Response>",
        ).unwrap();
        let position = parse_get_position_info_response(
            "<Response><RelTime>00:00:51</RelTime><TrackDuration>00:00:51</TrackDuration><AbsTime>END_OF_MEDIA</AbsTime></Response>",
        ).unwrap();
        let status = position.receiver_status(stopped, Some(&active_url), None, std::time::Instant::now());
        assert_eq!(status.dlna_media_status, DlnaMediaStatus::UnconfirmedEndOfMedia);
        assert!(!status.ended_naturally);
    }

    #[tokio::test]
    async fn rechecks_transport_when_playing_position_may_have_reset_at_eof() {
        use axum::{http::HeaderMap, routing::post, Router};
        use crate::casting::DlnaMediaStatus;
        use soia_protocol::CastPhaseDto;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        let playing = "<GetTransportInfoResponse><CurrentTransportState>PLAYING</CurrentTransportState></GetTransportInfoResponse>";
        let playing_error = "<Response><CurrentTransportState>PLAYING</CurrentTransportState><CurrentTransportStatus>ERROR_OCCURRED</CurrentTransportStatus></Response>";
        let stopped = include_str!("../fixtures/dlna_renderer/get-transport-info.xml");
        let reset_position = "<GetPositionInfoResponse><RelTime>00:00:00</RelTime><TrackDuration>00:01:00</TrackDuration></GetPositionInfoResponse>";
        let reset_with_marker = "<GetPositionInfoResponse><RelTime>00:00:00</RelTime><TrackDuration>00:01:00</TrackDuration><AbsTime>END_OF_MEDIA</AbsTime><TrackURI>http://127.0.0.1/current</TrackURI></GetPositionInfoResponse>";
        let responses = Arc::new(Mutex::new(VecDeque::from([
            ("GetTransportInfo", playing),
            ("GetPositionInfo", reset_position),
            ("GetTransportInfo", stopped),
            ("GetVolume", "<GetVolumeResponse><CurrentVolume>30</CurrentVolume></GetVolumeResponse>"),
            ("GetTransportInfo", playing),
            ("GetPositionInfo", reset_position),
            ("GetTransportInfo", playing),
            ("GetTransportInfo", playing),
            ("GetPositionInfo", reset_with_marker),
            ("GetTransportInfo", "<GetTransportInfoResponse/>"),
            ("GetTransportInfo", playing),
            ("GetPositionInfo", include_str!("../fixtures/dlna_renderer/get-position-info.xml")),
            ("GetTransportInfo", stopped),
            ("GetTransportInfo", playing),
            ("GetPositionInfo", "invalid XML"),
            ("GetTransportInfo", playing_error),
            ("GetPositionInfo", "invalid XML"),
        ])));
        let observed_requests = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new().route("/control", post({
            let responses = Arc::clone(&responses);
            let observed_requests = Arc::clone(&observed_requests);
            move |headers: HeaderMap| {
                let responses = Arc::clone(&responses);
                let observed_requests = Arc::clone(&observed_requests);
                async move {
                    let (action, response) = responses.lock().unwrap().pop_front().unwrap();
                    assert_eq!(
                        headers["soapaction"].to_str().unwrap(),
                        format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""),
                    );
                    observed_requests.lock().unwrap().push(Instant::now());
                    response
                }
            }
        }));
        let (av_transport, server) = serve_test_renderer(router).await;
        let client = super::control_client().unwrap();

        let (status, _) = read_receiver_status(&client, &av_transport, Some(&av_transport), None).await.unwrap();
        assert_eq!(status.phase, CastPhaseDto::Stopped);
        assert_eq!(status.position, Some(0.0));
        assert_eq!(status.duration, Some(60.0));
        assert_eq!(status.volume, Some(30.0));
        {
            let requests = observed_requests.lock().unwrap();
            let observed_at = status.observed_at.unwrap();
            assert!(observed_at >= requests[2], "observation precedes transport recheck");
            assert!(observed_at <= requests[3], "observation includes the later volume request");
        }

        let (status, _) = read_receiver_status(&client, &av_transport, None, None).await.unwrap();
        assert_eq!(status.phase, CastPhaseDto::Playing);
        assert_eq!(status.position, Some(0.0));

        let current_url = Url::parse("http://127.0.0.1/current").unwrap();
        let (status, _) = read_receiver_status(&client, &av_transport, None, Some(&current_url)).await.unwrap();
        assert_eq!(status.phase, CastPhaseDto::Playing);
        assert_eq!(status.position, None);
        assert_eq!(status.duration, Some(60.0));
        assert_eq!(status.dlna_media_status, DlnaMediaStatus::CurrentMedia);

        let (status, _) = read_receiver_status(&client, &av_transport, None, None).await.unwrap();
        assert_eq!(status.phase, CastPhaseDto::Stopped);
        assert_eq!(status.position, Some(0.0));
        assert_eq!(status.duration, Some(0.0));

        let (status, url) = read_receiver_status(&client, &av_transport, None, Some(&current_url)).await.unwrap();
        assert_eq!(status.dlna_media_status, DlnaMediaStatus::PositionUnavailable);
        assert_eq!(status.position, None);
        assert!(url.is_none());

        let (status, _) = read_receiver_status(&client, &av_transport, None, Some(&current_url)).await.unwrap();
        assert_eq!(status.dlna_media_status, DlnaMediaStatus::TransportError);
        assert!(responses.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_load_does_not_play_after_delayed_set_av_transport_uri() {
        use axum::{http::HeaderMap, routing::post, Router};
        use crate::casting::{CastLoadError, CastLoadGuard, CastProtocolAdapter};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        use tokio::sync::Notify;

        let set_uri_started = Arc::new(Notify::new());
        let allow_set_uri_reply = Arc::new(Notify::new());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new().route("/control", post({
            let set_uri_started = Arc::clone(&set_uri_started);
            let allow_set_uri_reply = Arc::clone(&allow_set_uri_reply);
            let requests = Arc::clone(&requests);
            move |headers: HeaderMap| {
                let set_uri_started = Arc::clone(&set_uri_started);
                let allow_set_uri_reply = Arc::clone(&allow_set_uri_reply);
                let requests = Arc::clone(&requests);
                async move {
                    let action = headers["soapaction"].to_str().unwrap().to_string();
                    let set_uri = action.ends_with("#SetAVTransportURI\"");
                    requests.lock().unwrap().push(action);
                    if set_uri {
                        set_uri_started.notify_one();
                        allow_set_uri_reply.notified().await;
                    }
                    "<Response><CurrentTransportState>PLAYING</CurrentTransportState></Response>"
                }
            }
        }));
        let (av_transport, server) = serve_test_renderer(router).await;
        let (adapter, session, media) = load_test_renderer(av_transport).await;
        let active = AtomicBool::new(true);
        let is_current = || active.load(Ordering::Acquire);
        let guard = CastLoadGuard::new(false, &is_current);
        let stop = async {
            set_uri_started.notified().await;
            active.store(false, Ordering::Release);
            allow_set_uri_reply.notify_one();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(adapter.load(&session, &media, guard), stop)
        }).await.unwrap();
        assert!(matches!(result, Err(CastLoadError::ReceiverMayHaveChanged(_))));
        assert_eq!(*requests.lock().unwrap(), ["\"urn:schemas-upnp-org:service:AVTransport:1#SetAVTransportURI\""]);
        server.abort();
    }

    #[tokio::test]
    async fn automatic_load_checks_old_transport_before_changing_receiver_uri() {
        use axum::{http::{HeaderMap, StatusCode}, routing::post, Router};
        use crate::casting::{CastLoadError, CastLoadGuard, CastProtocolAdapter, CastReceiverStatus, DlnaMediaStatus};
        use crate::core::playback_loading::PlaybackLoadCoordinator;
        use soia_protocol::CastPhaseDto;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        let playing = "<Response><CurrentTransportState>PLAYING</CurrentTransportState></Response>";
        let playing_error = "<Response><CurrentTransportState>PLAYING</CurrentTransportState><CurrentTransportStatus>ERROR_OCCURRED</CurrentTransportStatus></Response>";
        let stopped = include_str!("../fixtures/dlna_renderer/get-transport-info.xml");
        let early_stop = "<Response><RelTime>00:00:59.5</RelTime><TrackDuration>00:01:00</TrackDuration><TrackURI>http://127.0.0.1/previous</TrackURI></Response>";
        let finished = "<Response><RelTime>00:00:00</RelTime><TrackDuration>00:01:00</TrackDuration><TrackURI>http://127.0.0.1/previous</TrackURI></Response>";
        let explicit_finished = "<Response><RelTime>00:00:59</RelTime><TrackDuration>00:01:00</TrackDuration><AbsTime>END_OF_MEDIA</AbsTime><TrackURI>http://127.0.0.1/previous</TrackURI></Response>";
        let next_finished = "<Response><RelTime>00:00:00</RelTime><TrackDuration>00:01:00</TrackDuration><TrackURI>http://127.0.0.1/media</TrackURI></Response>";
        let frozen_current = "<Response><RelTime>00:00:50</RelTime><TrackDuration>00:00:51</TrackDuration><TrackURI>http://127.0.0.1/media</TrackURI></Response>";
        let cancellation_probe = "<Response><CurrentTransportState>PLAYING</CurrentTransportState><CurrentTransportStatus>OK</CurrentTransportStatus></Response>";
        let coordinator = Arc::new(PlaybackLoadCoordinator::new());
        let responses = Arc::new(Mutex::new(VecDeque::from([
            ("SetAVTransportURI", StatusCode::OK, "<Response/>"),
            ("Play", StatusCode::OK, "<Response/>"),
            ("GetTransportInfo", StatusCode::OK, playing),
            ("GetPositionInfo", StatusCode::OK, finished),
            ("GetTransportInfo", StatusCode::OK, playing),
            ("GetPositionInfo", StatusCode::OK, early_stop),
            ("GetTransportInfo", StatusCode::OK, stopped),
            ("GetPositionInfo", StatusCode::INTERNAL_SERVER_ERROR, "<Response/>"),
            ("GetTransportInfo", StatusCode::OK, playing),
            ("GetPositionInfo", StatusCode::INTERNAL_SERVER_ERROR, "<Response/>"),
            ("GetTransportInfo", StatusCode::OK, stopped),
            ("GetPositionInfo", StatusCode::OK, explicit_finished),
            ("GetTransportInfo", StatusCode::OK, playing_error),
            ("GetPositionInfo", StatusCode::OK, explicit_finished),
            ("GetTransportInfo", StatusCode::OK, playing),
            ("SetAVTransportURI", StatusCode::OK, "<Response/>"),
            ("Play", StatusCode::OK, "<Response/>"),
            ("GetTransportInfo", StatusCode::OK, playing),
            ("GetPositionInfo", StatusCode::OK, frozen_current),
            ("GetTransportInfo", StatusCode::OK, cancellation_probe),
            ("GetPositionInfo", StatusCode::OK, next_finished),
            ("GetTransportInfo", StatusCode::OK, stopped),
            ("SetAVTransportURI", StatusCode::OK, "<Response/>"),
            ("Play", StatusCode::INTERNAL_SERVER_ERROR, "<Response/>"),
        ])));
        let router = Router::new().route("/control", post({
            let responses = Arc::clone(&responses);
            let coordinator = Arc::clone(&coordinator);
            move |headers: HeaderMap| {
                let responses = Arc::clone(&responses);
                let coordinator = Arc::clone(&coordinator);
                async move {
                    let (action, status, body) = responses.lock().unwrap().pop_front().unwrap();
                    assert_eq!(
                        headers["soapaction"].to_str().unwrap(),
                        format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""),
                    );
                    if body == cancellation_probe {
                        let _ = coordinator.cancel();
                    }
                    (status, body)
                }
            }
        }));
        let (av_transport, server) = serve_test_renderer(router).await;
        let (adapter, session, media) = load_test_renderer(av_transport).await;
        let previous = CastMediaDescriptor { url: "http://127.0.0.1/previous".into(), ..media.clone() };
        assert!(adapter.load(&session, &previous, CastLoadGuard::UNGUARDED).await.unwrap().is_some());

        let receiver_matches = |status: &CastReceiverStatus| {
            status.phase == CastPhaseDto::Stopped && status.position == Some(0.0)
        };
        let guard = CastLoadGuard::new(true, &|| true).with_receiver_check(&receiver_matches);
        let confirms_explicit_end = |status: &CastReceiverStatus| status.dlna_media_status == DlnaMediaStatus::EndOfMedia;
        let explicit_guard = CastLoadGuard::new(true, &|| true).with_receiver_check(&confirms_explicit_end);
        assert!(matches!(adapter.load(&session, &media, explicit_guard).await,
            Err(CastLoadError::ReceiverStateChanged(status)) if status.phase == CastPhaseDto::Playing
                && status.dlna_media_status == DlnaMediaStatus::CurrentMedia && !status.media_replaced
        ));
        assert!(matches!(adapter.load(&session, &media, guard).await,
            Err(CastLoadError::ReceiverStateChanged(status)) if status.position == Some(59.5) && !status.media_replaced
        ));
        assert!(adapter.load(&session, &media, guard).await.unwrap().is_none());
        assert!(matches!(adapter.load(&session, &media, guard).await,
            Err(CastLoadError::ReceiverStateChanged(status)) if status.phase == CastPhaseDto::Stopped
                && status.dlna_media_status == DlnaMediaStatus::PositionUnavailable && !status.media_replaced
        ));
        assert!(matches!(adapter.load(&session, &media, explicit_guard).await,
            Err(CastLoadError::ReceiverStateChanged(status)) if status.phase == CastPhaseDto::Playing
                && status.dlna_media_status == DlnaMediaStatus::TransportError && !status.ended_naturally
        ));
        let next = adapter.load(&session, &media, explicit_guard).await.unwrap().unwrap();
        assert_eq!(next.phase, CastPhaseDto::Playing);
        let third = CastMediaDescriptor { url: "http://127.0.0.1/third".into(), ..media };
        let cancellation_revision = coordinator.cancellation_revision();
        let still_current = || coordinator.cancellation_revision() == cancellation_revision;
        let confirms_frozen_sample = |status: &CastReceiverStatus| {
            status.phase == CastPhaseDto::Playing
                && status.dlna_media_status == DlnaMediaStatus::CurrentMedia
                && status.position == Some(50.0) && status.duration == Some(51.0)
        };
        let guarded = CastLoadGuard::new(true, &still_current).with_receiver_check(&confirms_frozen_sample);
        assert!(adapter.load(&session, &third, guarded).await.unwrap().is_none());
        assert_ne!(coordinator.cancellation_revision(), cancellation_revision);
        assert!(matches!(adapter.load(&session, &third, guard).await, Err(CastLoadError::ReceiverMayHaveChanged(_))));
        assert!(responses.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn dlna_load_does_not_recheck_old_evidence_after_setting_next_uri() {
        use axum::{http::HeaderMap, routing::post, Router};
        use crate::casting::{CastLoadError, CastLoadGuard, CastProtocolAdapter, DlnaMediaStatus};
        use crate::core::playback_loading::PlaybackLoadCoordinator;
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let playing = "<Response><CurrentTransportState>PLAYING</CurrentTransportState></Response>";
        let frozen = "<Response><RelTime>00:00:50</RelTime><TrackDuration>00:00:51</TrackDuration><TrackURI>http://127.0.0.1/media</TrackURI></Response>";
        let next_uri_written = "<Response next_uri_written='true'/>";
        for stop_during_write in [false, true] {
            let old_evidence = Arc::new(AtomicBool::new(true));
            let coordinator = Arc::new(PlaybackLoadCoordinator::new());
            let mut script = VecDeque::from([
                ("SetAVTransportURI", "<Response/>"),
                ("Play", "<Response/>"),
                ("GetTransportInfo", playing),
                ("GetPositionInfo", frozen),
                ("GetTransportInfo", playing),
                ("SetAVTransportURI", next_uri_written),
            ]);
            if !stop_during_write {
                script.extend([("Play", "<Response/>"), ("GetTransportInfo", playing)]);
            }
            let responses = Arc::new(Mutex::new(script));
            let router = Router::new().route("/control", post({
                let responses = Arc::clone(&responses);
                let old_evidence = Arc::clone(&old_evidence);
                let coordinator = Arc::clone(&coordinator);
                move |headers: HeaderMap| {
                    let responses = Arc::clone(&responses);
                    let old_evidence = Arc::clone(&old_evidence);
                    let coordinator = Arc::clone(&coordinator);
                    async move {
                        let (action, body) = responses.lock().unwrap().pop_front().unwrap();
                        assert_eq!(headers["soapaction"].to_str().unwrap(), format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""));
                        if body == next_uri_written {
                            old_evidence.store(false, Ordering::Release);
                            if stop_during_write {
                                coordinator.cancel();
                            }
                        }
                        body
                    }
                }
            }));
            let (av_transport, server) = serve_test_renderer(router).await;
            let (adapter, session, media) = load_test_renderer(av_transport).await;
            assert!(adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().is_some());
            let cancellation_revision = coordinator.cancellation_revision();
            let current_intent = || cancellation_revision == coordinator.cancellation_revision();
            let current_evidence = || old_evidence.load(Ordering::Acquire);
            let receiver_matches = |status: &crate::casting::CastReceiverStatus| {
                status.dlna_media_status == DlnaMediaStatus::CurrentMedia && status.position == Some(50.0)
            };
            let guard = CastLoadGuard::new(true, &current_intent)
                .with_pre_write_check(&current_evidence)
                .with_receiver_check(&receiver_matches);
            let next = CastMediaDescriptor { url: "http://127.0.0.1/next".into(), ..media };
            let loaded = adapter.load(&session, &next, guard).await;
            assert!(!current_evidence());
            if stop_during_write {
                assert!(matches!(loaded, Err(CastLoadError::ReceiverMayHaveChanged(_))));
            } else {
                assert!(loaded.unwrap().is_some());
            }
            assert!(responses.lock().unwrap().is_empty());
            server.abort();
        }
    }

    #[tokio::test]
    async fn missing_track_uri_needs_fresh_current_uri_in_polling_and_before_load() {
        use axum::{http::{HeaderMap, StatusCode}, routing::post, Router};
        use crate::casting::{CastLoadError, CastLoadGuard, CastProtocolAdapter, CastReceiverStatus, DlnaMediaStatus};
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        let playing = "<Response><CurrentTransportState>PLAYING</CurrentTransportState></Response>";
        let stopped = include_str!("../fixtures/dlna_renderer/get-transport-info.xml");
        let finished = "<Response><RelTime>00:00:51</RelTime><TrackDuration>00:00:51</TrackDuration><AbsTime>END_OF_MEDIA</AbsTime><TrackURI> </TrackURI></Response>";
        let current = "<Response><CurrentURI>http://127.0.0.1/media</CurrentURI></Response>";
        let foreign = "<Response><CurrentURI>http://127.0.0.1/replacement</CurrentURI></Response>";
        let malformed = "<Response><CurrentURI>invalid</CurrentURI></Response>";
        let ok = StatusCode::OK;
        for (code, reply, expected) in [
            (ok, current, DlnaMediaStatus::EndOfMedia),
            (ok, foreign, DlnaMediaStatus::Unconfirmed),
            (ok, malformed, DlnaMediaStatus::UnconfirmedEndOfMedia),
            (ok, "<Response/>", DlnaMediaStatus::UnconfirmedEndOfMedia),
            (ok, "invalid XML", DlnaMediaStatus::MediaIdentityUnavailable),
            (ok, "<Fault><faultstring>Temporary failure</faultstring></Fault>", DlnaMediaStatus::MediaIdentityUnavailable),
            (StatusCode::SERVICE_UNAVAILABLE, "<Response/>", DlnaMediaStatus::MediaIdentityUnavailable),
        ] {
            let mut script = VecDeque::from([
                ("SetAVTransportURI", ok, "<Response/>"),
                ("Play", ok, "<Response/>"),
                ("GetTransportInfo", ok, playing),
                ("GetTransportInfo", ok, playing),
                ("GetPositionInfo", ok, finished),
                ("GetMediaInfo", ok, current),
            ]);
            if expected == DlnaMediaStatus::MediaIdentityUnavailable {
                script.extend([("GetTransportInfo", ok, stopped), ("GetPositionInfo", ok, finished), ("GetMediaInfo", code, reply)]);
            }
            script.extend([("GetPositionInfo", ok, finished), ("GetMediaInfo", code, reply), ("GetTransportInfo", ok, stopped)]);
            if reply == current {
                script.extend([("SetAVTransportURI", ok, "<Response/>"), ("Play", ok, "<Response/>"), ("GetTransportInfo", ok, playing)]);
            }
            let responses = Arc::new(Mutex::new(script));
            let router = Router::new().route("/control", post({
                let responses = Arc::clone(&responses);
                move |headers: HeaderMap| {
                    let responses = Arc::clone(&responses);
                    async move {
                        let (action, code, body) = responses.lock().unwrap().pop_front().unwrap();
                        assert_eq!(headers["soapaction"].to_str().unwrap(), format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""));
                        (code, body)
                    }
                }
            }));
            let (av_transport, server) = serve_test_renderer(router).await;
            let (adapter, session, media) = load_test_renderer(av_transport).await;
            assert!(adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().is_some());
            assert_eq!(adapter.status(&session).await.unwrap().dlna_media_status, DlnaMediaStatus::EndOfMedia);
            if expected == DlnaMediaStatus::MediaIdentityUnavailable {
                let status = adapter.status(&session).await.unwrap();
                assert_eq!(status.dlna_media_status, expected);
                assert!(!status.ended_naturally);
            }

            let confirms_end = |sample: &CastReceiverStatus| sample.dlna_media_status == DlnaMediaStatus::EndOfMedia;
            let guard = CastLoadGuard::new(true, &|| true).with_receiver_check(&confirms_end);
            let next = CastMediaDescriptor { url: "http://127.0.0.1/next".into(), ..media };
            let loaded = adapter.load(&session, &next, guard).await;
            if reply == current {
                assert!(loaded.unwrap().is_some());
            } else {
                assert!(matches!(loaded, Err(CastLoadError::ReceiverStateChanged(status))
                    if status.media_replaced == (reply == foreign) && status.dlna_media_status == expected
                        && !status.ended_naturally));
            }
            assert!(responses.lock().unwrap().is_empty());
            server.abort();
        }
    }

    #[tokio::test]
    async fn rollback_and_pending_disconnect_stop_only_a_confirmed_owned_uri() {
        use axum::{http::{HeaderMap, StatusCode}, routing::post, Router};
        use crate::casting::{CastLoadError, CastLoadGuard, CastProtocolAdapter};
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum WriteOutcome { Failed, Cancelled, Loaded }

        use WriteOutcome::{Cancelled, Failed, Loaded};
        let ok = StatusCode::OK;
        let playing = "<Response><CurrentTransportState>PLAYING</CurrentTransportState></Response>";
        let no_track = (ok, "<Response><TrackURI> </TrackURI></Response>");
        let missing_track = (StatusCode::SERVICE_UNAVAILABLE, "<Response/>");
        let malformed_track = (ok, "<Response><TrackURI>invalid</TrackURI></Response>");
        let previous_track = (ok, "<Response><TrackURI>http://127.0.0.1/media</TrackURI></Response>");
        let incoming_track = (ok, "<Response><TrackURI>http://127.0.0.1/next</TrackURI></Response>");
        let foreign_track = (ok, "<Response><TrackURI>http://127.0.0.1/foreign</TrackURI></Response>");
        let incoming_uri = (ok, "<Response><CurrentURI>http://127.0.0.1/next</CurrentURI></Response>");
        let foreign_uri = (ok, "<Response><CurrentURI>http://127.0.0.1/foreign</CurrentURI></Response>");
        let next_uri_written = "<Response next_uri_written='true'/>";
        for (write, track, current_uri, disconnect, should_stop) in [
            (Failed, foreign_track, None, false, false),
            (Failed, malformed_track, None, false, false),
            (Failed, no_track, Some(foreign_uri), false, false),
            (Failed, no_track, Some((ok, "<Response/>")), false, false),
            (Failed, missing_track, Some((StatusCode::SERVICE_UNAVAILABLE, "<Response/>")), false, false),
            (Failed, previous_track, None, false, true),
            (Cancelled, missing_track, Some(incoming_uri), false, true),
            (Cancelled, no_track, Some(foreign_uri), true, false),
            (Loaded, incoming_track, None, false, true),
            (Loaded, previous_track, None, false, false),
        ] {
            let write_code = if write == Failed { StatusCode::INTERNAL_SERVER_ERROR } else { ok };
            let mut script = VecDeque::from([
                ("SetAVTransportURI", ok, "<Response/>"),
                ("Play", ok, "<Response/>"),
                ("GetTransportInfo", ok, playing),
                ("SetAVTransportURI", write_code, next_uri_written),
            ]);
            if write == Loaded {
                script.extend([("Play", ok, "<Response/>"), ("GetTransportInfo", ok, playing)]);
            }
            script.push_back(("GetPositionInfo", track.0, track.1));
            if let Some((code, body)) = current_uri {
                script.push_back(("GetMediaInfo", code, body));
            }
            if should_stop {
                script.push_back(("Stop", ok, "<Response/>"));
            }
            let expected_requests = script.len();
            let responses = Arc::new(Mutex::new(script));
            let requests = Arc::new(AtomicUsize::new(0));
            let cancelled = Arc::new(AtomicBool::new(false));
            let router = Router::new().route("/control", post({
                let responses = Arc::clone(&responses);
                let requests = Arc::clone(&requests);
                let cancelled = Arc::clone(&cancelled);
                move |headers: HeaderMap| {
                    let responses = Arc::clone(&responses);
                    let requests = Arc::clone(&requests);
                    let cancelled = Arc::clone(&cancelled);
                    async move {
                        requests.fetch_add(1, Ordering::Relaxed);
                        let (action, code, body) = responses.lock().unwrap().pop_front().unwrap();
                        assert_eq!(headers["soapaction"].to_str().unwrap(), format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""));
                        if body == next_uri_written && write == Cancelled {
                            cancelled.store(true, Ordering::Release);
                        }
                        (code, body)
                    }
                }
            }));
            let (av_transport, server) = serve_test_renderer(router).await;
            let (adapter, session, media) = load_test_renderer(av_transport).await;
            assert!(adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().is_some());
            let current_intent = || !cancelled.load(Ordering::Acquire);
            let next = CastMediaDescriptor { url: "http://127.0.0.1/next".into(), ..media };
            let loaded = adapter.load(&session, &next, CastLoadGuard::new(false, &current_intent)).await;
            if write == Loaded {
                assert!(loaded.unwrap().is_some());
            } else {
                assert!(matches!(loaded, Err(CastLoadError::ReceiverMayHaveChanged(_))));
            }
            adapter.descriptions.lock().unwrap().clear();
            if disconnect {
                adapter.disconnect(&session).await.unwrap();
            } else {
                adapter.rollback_load(&session).await.unwrap();
            }
            assert!(adapter.sessions.lock().unwrap().is_empty());
            adapter.disconnect(&session).await.unwrap();
            assert_eq!(requests.load(Ordering::Relaxed), expected_requests);
            assert!(responses.lock().unwrap().is_empty());
            server.abort();
        }
    }

    #[tokio::test]
    async fn detected_media_takeover_prevents_stop_during_receiver_cleanup() {
        use axum::{http::HeaderMap, routing::post, Router};
        use crate::casting::{CastLoadError, CastLoadGuard, CastProtocolAdapter, CastProtocolCommand, DlnaMediaStatus};
        use soia_protocol::CastPhaseDto;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        let playing = "<Response><CurrentTransportState>PLAYING</CurrentTransportState></Response>";
        let stopped = include_str!("../fixtures/dlna_renderer/get-transport-info.xml");
        let current_finished = "<Response><RelTime>00:00:59</RelTime><TrackDuration>00:01:00</TrackDuration><AbsTime>END_OF_MEDIA</AbsTime><TrackURI>http://127.0.0.1/media</TrackURI></Response>";
        let replacement = "<Response><RelTime>00:00:12</RelTime><TrackDuration>00:01:00</TrackDuration><AbsTime>END_OF_MEDIA</AbsTime><TrackURI>http://127.0.0.1/replacement</TrackURI></Response>";
        for preflight in [false, true] {
            let mut script = VecDeque::from([
                ("SetAVTransportURI", "<Response/>"),
                ("Play", "<Response/>"),
                ("GetTransportInfo", playing),
                ("GetTransportInfo", playing),
                ("GetPositionInfo", current_finished),
            ]);
            if preflight {
                script.extend([("GetPositionInfo", replacement), ("GetTransportInfo", stopped)]);
            } else {
                script.extend([("GetTransportInfo", playing), ("GetPositionInfo", replacement)]);
            }
            let responses = Arc::new(Mutex::new(script));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let router = Router::new().route("/control", post({
                let responses = Arc::clone(&responses);
                let requests = Arc::clone(&requests);
                move |headers: HeaderMap| {
                    let responses = Arc::clone(&responses);
                    let requests = Arc::clone(&requests);
                    async move {
                        let action = headers["soapaction"].to_str().unwrap();
                        requests.lock().unwrap().push(action.to_string());
                        let (expected, body) = responses.lock().unwrap().pop_front().unwrap();
                        assert_eq!(action, format!("\"urn:schemas-upnp-org:service:AVTransport:1#{expected}\""));
                        body
                    }
                }
            }));
            let (av_transport, server) = serve_test_renderer(router).await;
            let (adapter, session, media) = load_test_renderer(av_transport).await;
            assert!(adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().is_some());
            let status = adapter.status(&session).await.unwrap();
            assert_eq!(status.phase, CastPhaseDto::Playing);
            assert_eq!(status.dlna_media_status, DlnaMediaStatus::EndOfMedia);

            if preflight {
                let next = CastMediaDescriptor { url: "http://127.0.0.1/next".into(), ..media };
                assert!(matches!(adapter.load(&session, &next, CastLoadGuard::new(true, &|| true)).await,
                    Err(CastLoadError::ReceiverStateChanged(status)) if status.media_replaced
                ));
            }
            let status = adapter.status(&session).await.unwrap();
            assert!(status.media_replaced);
            assert_eq!(status.phase, CastPhaseDto::Stopped);
            assert_eq!(status.position, None);
            assert_eq!(status.duration, None);
            assert!(!status.ended_naturally);
            assert_eq!(status.dlna_media_status, DlnaMediaStatus::Unconfirmed);
            assert!(adapter.command(&session, CastProtocolCommand::Stop).await.unwrap().media_replaced);
            adapter.disconnect(&session).await.unwrap();
            adapter.disconnect(&session).await.unwrap();
            assert_eq!(requests.lock().unwrap().len(), 7);
            assert!(responses.lock().unwrap().is_empty());
            server.abort();
        }
    }

    #[test]
    fn builds_renderer_status_soap_envelopes() {
        let av_transport = "urn:schemas-upnp-org:service:AVTransport:1";
        let rendering_control = "urn:schemas-upnp-org:service:RenderingControl:1";

        assert!(build_get_transport_info_envelope(av_transport).contains("GetTransportInfo"));
        assert!(build_get_position_info_envelope(av_transport).contains("GetPositionInfo"));
        assert!(build_get_media_info_envelope(av_transport).contains("GetMediaInfo"));
        let volume = build_get_volume_envelope(rendering_control);
        assert!(volume.contains("GetVolume"));
        assert!(volume.contains("<Channel>Master</Channel>"));
        let set_volume = build_set_volume_envelope(rendering_control, 37);
        assert!(set_volume.contains("SetVolume"));
        assert!(set_volume.contains("<DesiredVolume>37</DesiredVolume>"));
    }

    #[test]
    fn extracts_user_safe_upnp_error_from_soap_fault() {
        let fault = r#"
            <s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
              <s:Body><s:Fault>
                <faultcode>s:Client</faultcode>
                <faultstring>UPnPError</faultstring>
                <detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0">
                  <errorCode>701</errorCode>
                  <errorDescription>Transition not available</errorDescription>
                </UPnPError></detail>
              </s:Fault></s:Body>
            </s:Envelope>
        "#;

        assert_eq!(
            parse_soap_fault(fault).as_deref(),
            Some("UPnP error 701: Transition not available"),
        );
    }

    #[test]
    fn falls_back_to_the_soap_fault_string_when_no_upnp_error_is_present() {
        let fault = r#"
            <Envelope><Body><Fault>
              <faultstring>Invalid Action
                Please retry</faultstring>
            </Fault></Body></Envelope>
        "#;

        assert_eq!(
            parse_soap_fault(fault).as_deref(),
            Some("Invalid Action Please retry"),
        );
    }

    #[test]
    fn redacts_urls_and_lease_tokens_from_soap_faults() {
        let fault = r#"
            <Envelope><Body><Fault><detail>
              <UPnPError>
                <errorCode>714</errorCode>
                <errorDescription>Unable to load https://user:password@example.test/cast/media?token=secret</errorDescription>
              </UPnPError>
            </detail></Fault></Body></Envelope>
        "#;

        assert_eq!(
            parse_soap_fault(fault).as_deref(),
            Some("UPnP error 714: Unable to load [redacted]"),
        );
    }
}
