use super::super::{
    CastAdapterSession, CastLoadGuard, CastMediaDescriptor, CastProtocolAdapter, CastProtocolCommand,
    CastReceiverStatus,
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
}

impl DlnaRendererAdapter {
    pub(crate) fn new() -> Self {
        Self {
            descriptions: Mutex::new(HashMap::new()),
        }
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
            let description = self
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
            if description.services.av_transport.is_none() {
                return Err(device_error(
                    CastErrorCodeDto::DeviceUnsupported,
                    "DLNA device does not advertise AVTransport",
                    Some(&device.id),
                ));
            }
            if let Some(connection_manager) = description.services.connection_manager {
                match control_client() {
                    Ok(client) => match get_protocol_info(&client, &connection_manager).await {
                        Ok(sink_protocols) => {
                            self.cache_sink_protocols(&device.id, sink_protocols);
                        }
                        Err(error) => {
                            log::debug!(
                                "DLNA MediaRenderer GetProtocolInfo unavailable for {}: {}",
                                device.id,
                                error
                            );
                            self.cache_sink_protocols(&device.id, None);
                        }
                    },
                    Err(error) => {
                        log::debug!(
                            "DLNA MediaRenderer control client unavailable for {}: {}",
                            device.id,
                            error
                        );
                        self.cache_sink_protocols(&device.id, None);
                    }
                }
            }
            Ok(CastAdapterSession {
                id: uuid::Uuid::new_v4().to_string(),
                device_id: device.id.clone(),
            })
        })
    }

    fn load<'a>(
        &'a self,
        session: &'a CastAdapterSession,
        media: &'a CastMediaDescriptor,
        guard: CastLoadGuard<'a>,
    ) -> BoxFuture<'a, Result<Option<CastReceiverStatus>, CastErrorDto>> {
        Box::pin(async move {
            let description = self.description_for(&session.device_id)?;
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
            if !guard.is_current() {
                return Ok(None);
            }
            let set_uri = set_av_transport_uri(&client, &av_transport, media).await;
            if !guard.is_current() {
                return Ok(None);
            }
            set_uri.map_err(|error| {
                device_error(CastErrorCodeDto::LoadFailed, &error, Some(&session.device_id))
            })?;
            if let Err(error) = play(&client, &av_transport).await {
                if guard.is_current() {
                    return Err(device_error(CastErrorCodeDto::LoadFailed, &error, Some(&session.device_id)));
                }
                // Play may have reached the receiver even if the response failed. Core rolls
                // back the accepted handoff when Stop has arrived in the meantime.
            }
            let position = if media.position > 0.0 && guard.is_current() {
                match seek_absolute(&client, &av_transport, media.position).await {
                    Ok(()) => media.position,
                    Err(error) if guard.is_current() => {
                        return Err(device_error(CastErrorCodeDto::LoadFailed, &error, Some(&session.device_id)));
                    }
                    Err(_) => 0.0,
                }
            } else {
                0.0
            };
            let phase = match wait_for_load_confirmation(&client, &av_transport, guard).await {
                Ok(phase) => phase,
                Err(error) if guard.is_current() => {
                    return Err(device_error(CastErrorCodeDto::LoadFailed, &error, Some(&session.device_id)));
                }
                Err(_) => CastPhaseDto::Buffering,
            };
            Ok(Some(CastReceiverStatus {
                phase,
                position: Some(position),
                duration: media.duration,
                volume: None,
                muted: None,
                seekable: media
                    .duration
                    .is_some_and(|duration| duration.is_finite() && duration > 0.0),
                ended_naturally: false,
            }))
        })
    }

    fn command<'a>(
        &'a self,
        session: &'a CastAdapterSession,
        command: CastProtocolCommand,
    ) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
        Box::pin(async move {
            let description = self.description_for(&session.device_id)?;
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
                        .0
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
            read_receiver_status(&client, &av_transport, rendering_control.as_ref())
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
            let description = self.description_for(&session.device_id)?;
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
            read_receiver_status(&client, &av_transport, description.services.rendering_control.as_ref())
                .await
                .map_err(|error| {
                    device_error(CastErrorCodeDto::CommandFailed, &error, Some(&session.device_id))
                })
        })
    }

    fn disconnect<'a>(
        &'a self,
        session: &'a CastAdapterSession,
    ) -> BoxFuture<'a, Result<(), CastErrorDto>> {
        Box::pin(async move {
            if let Ok(description) = self.description_for(&session.device_id) {
                if let Some(av_transport) = description.services.av_transport {
                    if let Ok(client) = control_client() {
                        let _ = stop(&client, &av_transport).await;
                    }
                }
            }
            Ok(())
        })
    }
}

impl DlnaRendererAdapter {
    fn cache_sink_protocols(&self, device_id: &str, sink_protocols: Option<SinkProtocolInfo>) {
        let Ok(mut descriptions) = self.descriptions.lock() else {
            return;
        };
        if let Some(description) = descriptions.get_mut(device_id) {
            description.sink_protocols = sink_protocols;
        }
    }

    fn description_for(&self, device_id: &str) -> Result<RendererDescription, CastErrorDto> {
        self.descriptions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(device_id)
            .cloned()
            .ok_or_else(|| {
                device_error(
                    CastErrorCodeDto::LoadFailed,
                    "DLNA device description is no longer available; scan again",
                    Some(device_id),
                )
            })
    }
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
        let result = get_transport_phase(client, av_transport).await;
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
) -> Result<CastReceiverStatus, String> {
    let phase = get_transport_phase(client, av_transport).await?;
    let (position, duration) = match get_position_info(client, av_transport).await {
        Ok(status) => status,
        Err(error) => {
            log::debug!("DLNA GetPositionInfo unavailable: {error}");
            (None, None)
        }
    };
    // A renderer can reach EOF between the requests and report a reset position
    // alongside the earlier PLAYING phase. Recheck transport before publishing it.
    let (phase, position) = if phase == CastPhaseDto::Playing && position == Some(0.0)
        && duration.is_some_and(|duration| duration > 0.0)
    {
        match get_transport_phase(client, av_transport).await {
            Ok(rechecked_phase) => (rechecked_phase, position),
            Err(error) => {
                log::debug!("DLNA transport recheck unavailable: {error}");
                (phase, None)
            }
        }
    } else {
        (phase, position)
    };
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
    let seekable = is_seekable_position(position, duration);
    let ended_naturally = matches!(phase, soia_protocol::CastPhaseDto::Stopped)
        && position.zip(duration).is_some_and(|(position, duration)| {
            duration > 0.0 && position >= duration
        });
    Ok(CastReceiverStatus {
        phase,
        position,
        duration,
        volume,
        muted: None,
        seekable,
        ended_naturally,
    })
}

async fn get_transport_phase(
    client: &reqwest::Client,
    service: &DlnaService,
) -> Result<soia_protocol::CastPhaseDto, String> {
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
) -> Result<(Option<f64>, Option<f64>), String> {
    let body = post_soap(
        client,
        service,
        "GetPositionInfo",
        build_get_position_info_envelope(&service.service_type),
    )
    .await?;
    parse_get_position_info_response(&body)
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

fn parse_get_transport_info_response(xml: &str) -> Result<soia_protocol::CastPhaseDto, String> {
    let state = soap_response_text(xml, "CurrentTransportState")?;
    if state.eq_ignore_ascii_case("PLAYING") {
        return Ok(soia_protocol::CastPhaseDto::Playing);
    }
    if state.eq_ignore_ascii_case("PAUSED_PLAYBACK") || state.eq_ignore_ascii_case("PAUSED_RECORDING") {
        return Ok(soia_protocol::CastPhaseDto::Paused);
    }
    if state.eq_ignore_ascii_case("TRANSITIONING") {
        return Ok(soia_protocol::CastPhaseDto::Buffering);
    }
    if state.eq_ignore_ascii_case("STOPPED") || state.eq_ignore_ascii_case("NO_MEDIA_PRESENT") {
        return Ok(soia_protocol::CastPhaseDto::Stopped);
    }
    Err(format!("unknown DLNA transport state: {state}"))
}

fn parse_get_position_info_response(xml: &str) -> Result<(Option<f64>, Option<f64>), String> {
    Ok((
        soap_response_text(xml, "RelTime")
            .ok()
            .and_then(|value| parse_dlna_rel_time(&value)),
        soap_response_text(xml, "TrackDuration")
            .ok()
            .and_then(|value| parse_dlna_rel_time(&value)),
    ))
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
    document
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case(name))
        .and_then(|node| node.text())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("DLNA SOAP response has no {name}"))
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
        build_get_position_info_envelope, build_get_protocol_info_envelope,
        build_get_transport_info_envelope, build_get_volume_envelope, build_pause_envelope,
        build_play_envelope, build_seek_envelope, build_set_av_transport_uri_envelope,
        build_set_volume_envelope, build_stop_envelope, format_dlna_rel_time,
        is_seekable_position,
        location_ipv4_for_response, parse_get_position_info_response,
        parse_get_protocol_info_response, parse_get_transport_info_response,
        parse_get_volume_response, parse_renderer_description, parse_scpd_actions,
        parse_soap_fault, read_receiver_status, udn_from_usn, DlnaService, RendererServices,
    };
    use crate::casting::CastMediaDescriptor;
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
            .unwrap(),
            soia_protocol::CastPhaseDto::Stopped,
        );
        assert_eq!(
            parse_get_position_info_response(include_str!(
                "../fixtures/dlna_renderer/get-position-info.xml"
            ))
            .unwrap(),
            (Some(0.0), Some(0.0)),
        );
        assert_eq!(
            parse_get_volume_response(include_str!("../fixtures/dlna_renderer/get-volume.xml"))
                .unwrap(),
            Some(0.0),
        );
    }

    #[tokio::test]
    async fn rechecks_transport_when_playing_position_may_have_reset_at_eof() {
        use axum::{http::HeaderMap, routing::post, Router};
        use soia_protocol::CastPhaseDto;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        let playing = "<GetTransportInfoResponse><CurrentTransportState>PLAYING</CurrentTransportState></GetTransportInfoResponse>";
        let stopped = include_str!("../fixtures/dlna_renderer/get-transport-info.xml");
        let reset_position = "<GetPositionInfoResponse><RelTime>00:00:00</RelTime><TrackDuration>00:01:00</TrackDuration></GetPositionInfoResponse>";
        let responses = Arc::new(Mutex::new(VecDeque::from([
            ("GetTransportInfo", playing),
            ("GetPositionInfo", reset_position),
            ("GetTransportInfo", stopped),
            ("GetTransportInfo", playing),
            ("GetPositionInfo", reset_position),
            ("GetTransportInfo", playing),
            ("GetTransportInfo", playing),
            ("GetPositionInfo", reset_position),
            ("GetTransportInfo", "<GetTransportInfoResponse/>"),
        ])));
        let router = Router::new().route("/control", post({
            let responses = Arc::clone(&responses);
            move |headers: HeaderMap| {
                let responses = Arc::clone(&responses);
                async move {
                    let (action, response) = responses.lock().unwrap().pop_front().unwrap();
                    assert_eq!(
                        headers["soapaction"].to_str().unwrap(),
                        format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\""),
                    );
                    response
                }
            }
        }));
        let (av_transport, server) = serve_test_renderer(router).await;
        let client = super::control_client().unwrap();

        let status = read_receiver_status(&client, &av_transport, None).await.unwrap();
        assert_eq!(status.phase, CastPhaseDto::Stopped);
        assert_eq!(status.position, Some(0.0));
        assert_eq!(status.duration, Some(60.0));

        let status = read_receiver_status(&client, &av_transport, None).await.unwrap();
        assert_eq!(status.phase, CastPhaseDto::Playing);
        assert_eq!(status.position, Some(0.0));

        let status = read_receiver_status(&client, &av_transport, None).await.unwrap();
        assert_eq!(status.phase, CastPhaseDto::Playing);
        assert_eq!(status.position, None);
        assert_eq!(status.duration, Some(60.0));
        assert!(responses.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_load_does_not_play_after_delayed_set_av_transport_uri() {
        use super::{DlnaRendererAdapter, RendererDescription};
        use axum::{http::HeaderMap, routing::post, Router};
        use crate::casting::{CastAdapterSession, CastLoadGuard, CastProtocolAdapter};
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
        let adapter = DlnaRendererAdapter::new();
        let session = CastAdapterSession { id: "session".into(), device_id: "renderer".into() };
        adapter.descriptions.lock().unwrap().insert(session.device_id.clone(), RendererDescription {
            udn: None,
            name: None,
            model_name: None,
            services: RendererServices { av_transport: Some(av_transport), ..Default::default() },
            sink_protocols: None,
        });
        let media = CastMediaDescriptor {
            url: "http://127.0.0.1/media".into(),
            title: None,
            mime_type: Some("video/mp4".into()),
            duration: None,
            position: 0.0,
        };
        let active = AtomicBool::new(true);
        let is_current = || active.load(Ordering::Acquire);
        let guard = CastLoadGuard::new(true, &is_current);
        let stop = async {
            set_uri_started.notified().await;
            active.store(false, Ordering::Release);
            allow_set_uri_reply.notify_one();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(adapter.load(&session, &media, guard), stop)
        }).await.unwrap();
        assert!(result.unwrap().is_none());
        assert_eq!(*requests.lock().unwrap(), ["\"urn:schemas-upnp-org:service:AVTransport:1#SetAVTransportURI\""]);
        server.abort();
    }

    #[test]
    fn builds_renderer_status_soap_envelopes() {
        let av_transport = "urn:schemas-upnp-org:service:AVTransport:1";
        let rendering_control = "urn:schemas-upnp-org:service:RenderingControl:1";

        assert!(build_get_transport_info_envelope(av_transport).contains("GetTransportInfo"));
        assert!(build_get_position_info_envelope(av_transport).contains("GetPositionInfo"));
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
