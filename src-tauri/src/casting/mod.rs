#![allow(dead_code)]

//! Protocol-neutral casting boundary.
//!
//! Discovery sockets and receiver transports remain behind adapters; Core only owns the shared
//! session lifecycle and client-safe state.

pub(crate) mod source;
pub(crate) mod discovery;
mod protocols;
mod progress;
mod service;
mod state;
#[cfg(test)]
pub(crate) mod fixture;

pub(crate) use protocols::{ChromecastAdapter, DlnaRendererAdapter};
pub(crate) use service::CastingService;
pub(crate) use source::CastMediaSource;

use futures_util::future::BoxFuture;
use soia_protocol::{
    CastDeviceDto, CastErrorDto, CastPhaseDto, CastProtocolDto,
};
use std::time::Instant;

#[derive(Clone, Debug)]
pub(crate) struct CastMediaDescriptor {
    /// Session-scoped media gateway URL. It is never sent to UI clients.
    pub url: String,
    pub title: Option<String>,
    pub mime_type: Option<String>,
    pub duration: Option<f64>,
    pub position: f64,
}

#[derive(Clone, Copy)]
pub(crate) struct CastLoadGuard<'a> {
    automatic: bool,
    is_current: &'a (dyn Fn() -> bool + Sync),
    pre_write_check: Option<&'a (dyn Fn() -> bool + Sync)>,
    receiver_check: Option<&'a (dyn Fn(&CastReceiverStatus) -> bool + Sync)>,
}

impl<'a> CastLoadGuard<'a> {
    pub(crate) const UNGUARDED: Self = Self::new(false, &|| true);

    pub(crate) const fn new(automatic: bool, is_current: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self { automatic, is_current, pre_write_check: None, receiver_check: None }
    }

    pub(crate) fn is_automatic(self) -> bool {
        self.automatic
    }

    pub(crate) fn is_current(self) -> bool {
        (self.is_current)()
    }

    /// Old-media evidence is relevant until the receiver can first be mutated. Once a write
    /// begins, only the playback intent should be checked to allow the accepted handoff to finish.
    pub(crate) fn can_begin_receiver_load(self) -> bool {
        self.is_current() && self.pre_write_check.is_none_or(|check| check())
    }

    pub(crate) fn with_pre_write_check(mut self, check: &'a (dyn Fn() -> bool + Sync)) -> Self {
        self.pre_write_check = Some(check);
        self
    }

    pub(crate) fn with_receiver_check(mut self, check: &'a (dyn Fn(&CastReceiverStatus) -> bool + Sync)) -> Self {
        self.receiver_check = Some(check);
        self
    }

    pub(crate) fn accepts_receiver(&self, status: &CastReceiverStatus) -> bool {
        self.receiver_check.is_none_or(|check| check(status))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CastAdapterSession {
    /// Adapter-owned remote session identity; Core will wrap it in its own cast session ID.
    pub id: String,
    pub device_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DlnaMediaStatus {
    #[default]
    Unconfirmed,
    CurrentMedia,
    EndOfMedia,
    UnconfirmedEndOfMedia,
    MediaIdentityUnavailable,
    PositionUnavailable,
    TransportError,
}

#[derive(Clone, Debug)]
pub(crate) struct CastReceiverStatus {
    pub phase: CastPhaseDto,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub volume: Option<f64>,
    pub muted: Option<bool>,
    pub seekable: bool,
    /// True only when the receiver explicitly reports that media reached its natural end, or a
    /// protocol with no explicit reason can safely infer that from a stopped position at duration.
    pub ended_naturally: bool,
    pub media_replaced: bool,
    pub dlna_media_status: DlnaMediaStatus,
    /// Monotonic time of the playback observation, before optional reads such as volume.
    pub observed_at: Option<Instant>,
}

#[derive(Debug)]
pub(crate) enum CastLoadError {
    BeforeReceiverChange(CastErrorDto),
    ReceiverMayHaveChanged(CastErrorDto),
    ReceiverStateChanged(CastReceiverStatus),
}

impl CastLoadError {
    pub(crate) fn into_error(self) -> CastErrorDto {
        match self {
            Self::BeforeReceiverChange(error) | Self::ReceiverMayHaveChanged(error) => error,
            Self::ReceiverStateChanged(_) => CastErrorDto {
                code: soia_protocol::CastErrorCodeDto::LoadFailed,
                message: "receiver playback changed before the load".into(),
                device_id: None,
            },
        }
    }
}

impl From<CastErrorDto> for CastLoadError {
    fn from(error: CastErrorDto) -> Self {
        Self::BeforeReceiverChange(error)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CastProtocolCommand {
    Play,
    Pause,
    SeekAbsolute { position: f64 },
    SeekRelative { seconds: f64 },
    Stop,
    SetVolume { volume: f64 },
    SetMuted { muted: bool },
}

/// Common receiver contract. SOAP, mDNS, TLS, protobuf, and transport identifiers stay behind
/// this trait so `CastingService` can route one set of playback commands for every protocol.
pub(crate) trait CastProtocolAdapter: Send + Sync {
    fn protocol(&self) -> CastProtocolDto;

    fn discover<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CastDeviceDto>, CastErrorDto>>;

    fn connect<'a>(
        &'a self,
        device: &'a CastDeviceDto,
    ) -> BoxFuture<'a, Result<CastAdapterSession, CastErrorDto>>;

    /// Skip only before making changes. Report a possibly applied load separately so Core can
    /// clean up the receiver and its local mirror together.
    fn load<'a>(
        &'a self,
        session: &'a CastAdapterSession,
        media: &'a CastMediaDescriptor,
        guard: CastLoadGuard<'a>,
    ) -> BoxFuture<'a, Result<Option<CastReceiverStatus>, CastLoadError>>;

    fn command<'a>(
        &'a self,
        session: &'a CastAdapterSession,
        command: CastProtocolCommand,
    ) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>>;

    fn status<'a>(
        &'a self,
        session: &'a CastAdapterSession,
    ) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>>;

    fn disconnect<'a>(
        &'a self,
        session: &'a CastAdapterSession,
    ) -> BoxFuture<'a, Result<(), CastErrorDto>>;

    /// Cleans up an interrupted load whose writes may have reached the receiver.
    fn rollback_load<'a>(
        &'a self,
        session: &'a CastAdapterSession,
    ) -> BoxFuture<'a, Result<(), CastErrorDto>> {
        Box::pin(async move {
            let _ = self.command(session, CastProtocolCommand::Stop).await;
            self.disconnect(session).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soia_protocol::{CastCapabilitiesDto, CastErrorCodeDto};

    struct FakeAdapter {
        protocol: CastProtocolDto,
        device_id: &'static str,
    }

    impl FakeAdapter {
        fn status() -> CastReceiverStatus {
            CastReceiverStatus {
                phase: CastPhaseDto::Playing,
                position: Some(12.0),
                duration: Some(60.0),
                volume: Some(35.0),
                muted: Some(false),
                seekable: true,
                ended_naturally: false,
                media_replaced: false,
                dlna_media_status: Default::default(),
                observed_at: None,
            }
        }
    }

    impl CastProtocolAdapter for FakeAdapter {
        fn protocol(&self) -> CastProtocolDto { self.protocol.clone() }

        fn discover<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CastDeviceDto>, CastErrorDto>> {
            Box::pin(async move {
                Ok(vec![CastDeviceDto {
                    id: self.device_id.to_string(),
                    protocol: self.protocol(),
                    name: "Test receiver".to_string(),
                    model_name: None,
                    address: "192.0.2.10".to_string(),
                    capabilities: CastCapabilitiesDto {
                        play: true, pause: true, seek: true, stop: true, volume: true,
                    },
                    last_seen_at: 1,
                }])
            })
        }

        fn connect<'a>(&'a self, device: &'a CastDeviceDto) -> BoxFuture<'a, Result<CastAdapterSession, CastErrorDto>> {
            Box::pin(async move { Ok(CastAdapterSession { id: "remote-session".to_string(), device_id: device.id.clone() }) })
        }

        fn load<'a>(&'a self, _session: &'a CastAdapterSession, _media: &'a CastMediaDescriptor, guard: CastLoadGuard<'a>) -> BoxFuture<'a, Result<Option<CastReceiverStatus>, CastLoadError>> {
            Box::pin(async move { Ok(guard.is_current().then(Self::status)) })
        }

        fn command<'a>(&'a self, _session: &'a CastAdapterSession, _command: CastProtocolCommand) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
            Box::pin(async move { Ok(Self::status()) })
        }

        fn status<'a>(&'a self, _session: &'a CastAdapterSession) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
            Box::pin(async move { Ok(Self::status()) })
        }

        fn disconnect<'a>(&'a self, _session: &'a CastAdapterSession) -> BoxFuture<'a, Result<(), CastErrorDto>> {
            Box::pin(async move { Ok(()) })
        }
    }

    #[test]
    fn fake_adapters_cover_two_protocols_without_protocol_leaks() {
        let adapters: Vec<Box<dyn CastProtocolAdapter>> = vec![
            Box::new(FakeAdapter { protocol: CastProtocolDto::Dlna, device_id: "uuid:dlna-1" }),
            Box::new(FakeAdapter { protocol: CastProtocolDto::Chromecast, device_id: "cast-1" }),
        ];
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let discovered = adapters
            .iter()
            .flat_map(|adapter| runtime.block_on(adapter.discover()).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].protocol, CastProtocolDto::Dlna);
        assert_eq!(discovered[1].protocol, CastProtocolDto::Chromecast);
        assert!(discovered.iter().all(|device| device.capabilities.seek));

        let media = CastMediaDescriptor {
            url: "http://192.0.2.1:1234/cast/lease/media".to_string(),
            title: Some("Test video".to_string()),
            mime_type: Some("video/mp4".to_string()),
            duration: Some(60.0),
            position: 12.0,
        };
        let session = runtime.block_on(adapters[0].connect(&discovered[0])).unwrap();
        let loaded = runtime.block_on(adapters[0].load(&session, &media, CastLoadGuard::UNGUARDED)).unwrap().unwrap();
        let paused = runtime
            .block_on(adapters[0].command(&session, CastProtocolCommand::Pause))
            .unwrap();
        let current = runtime.block_on(adapters[0].status(&session)).unwrap();
        runtime.block_on(adapters[0].disconnect(&session)).unwrap();

        assert_eq!(session.device_id, "uuid:dlna-1");
        assert_eq!(loaded.phase, CastPhaseDto::Playing);
        assert_eq!(paused.position, Some(12.0));
        assert_eq!(current.duration, Some(60.0));
        assert_eq!(current.volume, Some(35.0));
        assert_eq!(current.muted, Some(false));
        assert!(current.seekable);

        let error = CastErrorDto {
            code: CastErrorCodeDto::LoadFailed,
            message: "receiver rejected the media".to_string(),
            device_id: Some(discovered[0].id.clone()),
        };
        assert_eq!(error.device_id.as_deref(), Some("uuid:dlna-1"));
    }

    #[test]
    fn real_renderer_fixture_is_redacted_and_has_required_dlna_services() {
        let ssdp = include_str!("fixtures/dlna_renderer/ssdp-response.txt");
        assert!(ssdp.contains("ST: urn:schemas-upnp-org:device:MediaRenderer:1"));
        assert!(ssdp.contains("LOCATION: http://192.0.2.20:25826/description.xml"));
        assert!(!ssdp.contains("192.168."));

        let description = roxmltree::Document::parse(include_str!("fixtures/dlna_renderer/description.xml")).unwrap();
        let service_types = description
            .descendants()
            .filter(|node| node.has_tag_name("serviceType"))
            .filter_map(|node| node.text())
            .collect::<Vec<_>>();
        assert!(service_types.contains(&"urn:schemas-upnp-org:service:ConnectionManager:1"));
        assert!(service_types.contains(&"urn:schemas-upnp-org:service:AVTransport:1"));
        assert!(service_types.contains(&"urn:schemas-upnp-org:service:RenderingControl:1"));

        let protocol_info = include_str!("fixtures/dlna_renderer/get-protocol-info.xml");
        assert!(protocol_info.contains("video/mp4"));
        assert!(protocol_info.contains("video/mkv"));

        let transport_info = include_str!("fixtures/dlna_renderer/get-transport-info.xml");
        let position_info = include_str!("fixtures/dlna_renderer/get-position-info.xml");
        assert!(transport_info.contains("<CurrentTransportState>STOPPED</CurrentTransportState>"));
        assert!(position_info.contains("https://redacted.invalid/media"));
        assert!(!position_info.contains("192.168."));
    }
}
