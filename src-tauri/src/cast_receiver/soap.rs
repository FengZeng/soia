//! UPnP v1 service contracts. The same table drives SCPD, SOAPAction validation
//! and the names/order of the result arguments.
use super::description::service_type;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request, Response, StatusCode};
use roxmltree::{Document, Node, ParsingOptions};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const ENVELOPE: &str = "http://schemas.xmlsoap.org/soap/envelope/";
const MAX_XML: usize = 64 * 1024;

pub(super) struct Spec {
    pub action: Action,
    service: &'static str,
    name: &'static str,
    inputs: &'static str,
    outputs: &'static str,
}

macro_rules! contracts {
    ($($service:literal { $($action:ident ($input:literal => $output:literal)),+ $(,)? })+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(super) enum Action { $($($action,)+)+ }
        pub(super) const SPECS: &[Spec] = &[$($(Spec {
            service: $service, action: Action::$action, name: stringify!($action),
            inputs: $input, outputs: $output,
        },)+)+];
    }
}

// Each argument may refer to a different service state variable after ':'.
contracts! {
    "AVTransport" {
        SetAVTransportURI("InstanceID CurrentURI:AVTransportURI CurrentURIMetaData:AVTransportURIMetaData" => ""),
        Play("InstanceID Speed:TransportPlaySpeed" => ""),
        Pause("InstanceID" => ""),
        Stop("InstanceID" => ""),
        Seek("InstanceID Unit:A_ARG_TYPE_SeekMode Target:A_ARG_TYPE_SeekTarget" => ""),
        GetTransportInfo("InstanceID" => "CurrentTransportState:TransportState CurrentTransportStatus:TransportStatus CurrentSpeed:TransportPlaySpeed"),
        GetPositionInfo("InstanceID" => "Track:CurrentTrack TrackDuration:CurrentTrackDuration TrackMetaData:CurrentTrackMetaData TrackURI:CurrentTrackURI RelTime:RelativeTimePosition AbsTime:AbsoluteTimePosition RelCount:RelativeCounterPosition AbsCount:AbsoluteCounterPosition"),
        GetMediaInfo("InstanceID" => "NrTracks:NumberOfTracks MediaDuration:CurrentMediaDuration CurrentURI:AVTransportURI CurrentURIMetaData:AVTransportURIMetaData NextURI:NextAVTransportURI NextURIMetaData:NextAVTransportURIMetaData PlayMedium:PlaybackStorageMedium RecordMedium:RecordStorageMedium WriteStatus:RecordMediumWriteStatus"),
        GetCurrentTransportActions("InstanceID" => "Actions:CurrentTransportActions"),
        GetDeviceCapabilities("InstanceID" => "PlayMedia:PossiblePlaybackStorageMedia RecMedia:PossibleRecordStorageMedia RecQualityModes:PossibleRecordQualityModes"),
        GetTransportSettings("InstanceID" => "PlayMode:CurrentPlayMode RecQualityMode:CurrentRecordQualityMode"),
    }
    "RenderingControl" {
        GetVolume("InstanceID Channel" => "CurrentVolume:Volume"),
        SetVolume("InstanceID Channel DesiredVolume:Volume" => ""),
        GetMute("InstanceID Channel" => "CurrentMute:Mute"),
        SetMute("InstanceID Channel DesiredMute:Mute" => ""),
    }
    "ConnectionManager" {
        GetProtocolInfo("" => "Source:SourceProtocolInfo Sink:SinkProtocolInfo"),
        GetCurrentConnectionIDs("" => "ConnectionIDs:CurrentConnectionIDs"),
        GetCurrentConnectionInfo("ConnectionID:A_ARG_TYPE_ConnectionID" => "RcsID:A_ARG_TYPE_RcsID AVTransportID:A_ARG_TYPE_AVTransportID ProtocolInfo:A_ARG_TYPE_ProtocolInfo PeerConnectionManager:A_ARG_TYPE_ConnectionManager PeerConnectionID:A_ARG_TYPE_ConnectionID Direction:A_ARG_TYPE_Direction Status:A_ARG_TYPE_ConnectionStatus"),
    }
}

fn arguments(list: &str) -> impl Iterator<Item = (&str, &str)> {
    list.split_ascii_whitespace().map(|arg| match arg {
        "InstanceID" => (arg, "A_ARG_TYPE_InstanceID"),
        "Channel" => (arg, "A_ARG_TYPE_Channel"),
        _ => arg.split_once(':').unwrap_or((arg, arg)),
    })
}

pub(super) fn scpd(service: &str) -> String {
    let mut xml = String::from(r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0"><specVersion><major>1</major><minor>0</minor></specVersion><actionList>"#);
    let mut variables = BTreeMap::new();
    for spec in SPECS.iter().filter(|s| s.service == service) {
        xml.push_str(&format!("<action><name>{}</name><argumentList>", spec.name));
        for (direction, list) in [("in", spec.inputs), ("out", spec.outputs)] {
            for (name, variable) in arguments(list) {
                xml.push_str(&format!("<argument><name>{name}</name><direction>{direction}</direction><relatedStateVariable>{variable}</relatedStateVariable></argument>"));
                let kind = match variable {
                    "Volume" => "ui2",
                    "Mute" => "boolean",
                    "A_ARG_TYPE_InstanceID" | "NumberOfTracks" | "CurrentTrack" => "ui4",
                    "A_ARG_TYPE_ConnectionID" | "A_ARG_TYPE_RcsID" | "A_ARG_TYPE_AVTransportID" |
                    "RelativeCounterPosition" | "AbsoluteCounterPosition" => "i4",
                    v if v.ends_with("URI") => "uri",
                    _ => "string",
                };
                variables.insert(variable, kind);
            }
        }
        xml.push_str("</argumentList></action>");
    }
    xml.push_str("</actionList><serviceStateTable>");
    for (name, kind) in variables {
        xml.push_str(&format!(r#"<stateVariable sendEvents="no"><name>{name}</name><dataType>{kind}</dataType>"#));
        match name {
            "Volume" => xml.push_str("<allowedValueRange><minimum>0</minimum><maximum>100</maximum><step>1</step></allowedValueRange>"),
            "A_ARG_TYPE_Channel" | "A_ARG_TYPE_SeekMode" | "TransportPlaySpeed" => {
                let value = match name { "A_ARG_TYPE_Channel" => "Master", "TransportPlaySpeed" => "1", _ => "REL_TIME" };
                xml.push_str(&format!("<allowedValueList><allowedValue>{value}</allowedValue></allowedValueList>"));
            }
            _ => {}
        }
        xml.push_str("</stateVariable>");
    }
    xml.push_str("</serviceStateTable></scpd>");
    xml
}

pub(super) type Fault = u16;
pub(super) type Reply = Result<Vec<String>, Fault>;

// Several polls can be in flight for the same request. Only the first
// successful HTTP write determines whether the response met the deadline.
pub(super) struct DeliveryReceipt {
    requested: Instant,
    deadline: Instant,
    sent_at: OnceLock<Instant>,
    wake: Notify,
}

impl DeliveryReceipt {
    pub fn new(timeout: Duration) -> Self {
        let requested = Instant::now();
        Self { requested, deadline: requested + timeout, sent_at: OnceLock::new(), wake: Notify::new() }
    }

    pub async fn wait(&self) {
        let _ = tokio::time::timeout_at(self.deadline.into(), self.wake.notified()).await;
    }

    pub fn cancel(&self) { self.wake.notify_one(); }

    pub fn timed_out(&self) -> bool {
        Instant::now() >= self.deadline && self.delivered_after().is_none()
    }

    pub fn elapsed(&self) -> Duration { self.requested.elapsed() }

    pub fn delivered_after(&self) -> Option<Duration> {
        self.sent_at.get().copied().filter(|at| *at < self.deadline).map(|at| at - self.requested)
    }
}

// Each HTTP connection carries one SOAP reply.
#[derive(Clone, Default)]
pub(super) struct Delivery(Arc<OnceLock<Arc<DeliveryReceipt>>>);

impl Delivery {
    pub fn on_sent(&self, receipt: Arc<DeliveryReceipt>) {
        let _ = self.0.set(receipt);
    }

    pub fn sent(self) {
        if let Some(receipt) = self.0.get() {
            receipt.sent_at.get_or_init(Instant::now);
            receipt.wake.notify_one();
        }
    }
}

pub(super) struct Call {
    spec: &'static Spec,
    pub args: BTreeMap<String, String>,
    pub delivery: Delivery,
}

pub(super) fn document(text: &str) -> Result<Document<'_>, Fault> {
    Document::parse_with_options(text, ParsingOptions {
        allow_dtd: false, nodes_limit: 2048, ..Default::default()
    }).map_err(|_| 402u16)
}

fn only_element<'a, 'b>(node: Node<'a, 'b>) -> Result<Node<'a, 'b>, Fault> {
    let mut children = node.children().filter(Node::is_element);
    let first = children.next().ok_or(402u16)?;
    if children.next().is_some() { return Err(402); }
    Ok(first)
}

impl Call {
    pub fn action(&self) -> Action { self.spec.action }

    pub fn parse(service: &str, header: &str, text: &str, delivery: Delivery) -> Result<Self, Fault> {
        let (namespace, action) = header.trim().trim_matches('"').split_once('#').ok_or(401u16)?;
        let spec = SPECS.iter().find(|s| s.service == service && s.name == action).ok_or(401u16)?;
        if namespace != service_type(service) { return Err(401); }
        let doc = document(text)?;
        let envelope = doc.root_element();
        if !envelope.has_tag_name((ENVELOPE, "Envelope")) { return Err(402); }
        let mut bodies = envelope.children().filter(|n| n.has_tag_name((ENVELOPE, "Body")));
        let node = only_element(bodies.next().ok_or(402u16)?)?;
        if bodies.next().is_some() || !node.has_tag_name((namespace, action)) { return Err(401); }
        let mut args = BTreeMap::new();
        for arg in node.children().filter(Node::is_element) {
            let key = arg.tag_name().name();
            // Bilibili appends these vendor fields even for ordinary MP4 URLs.
            // Treat them as opaque text, never as media options or extra URLs.
            let extension = spec.action == Action::SetAVTransportURI && matches!(key, "SourceId" | "ExtendData");
            if arg.children().any(|n| n.is_element()) || (!extension && !arguments(spec.inputs).any(|(name, _)| name == key)) {
                return Err(402);
            }
            let value: String = arg.children().filter(|n| n.is_text()).filter_map(|n| n.text()).collect();
            if args.insert(key.to_owned(), value.trim().to_owned()).is_some() { return Err(402); }
        }
        args.remove("SourceId");
        args.remove("ExtendData");
        for (name, _) in arguments(spec.inputs) {
            if !args.contains_key(name) && name != "CurrentURIMetaData" { return Err(402); }
        }
        if args.get("InstanceID").is_some_and(|v| v != "0") {
            return Err(if service == "RenderingControl" { 702 } else { 718 });
        }
        if args.get("Channel").is_some_and(|v| v != "Master") { return Err(402); }
        if args.get("ConnectionID").is_some_and(|v| v != "0") { return Err(706); }
        if args.get("Speed").is_some_and(|v| v != "1") { return Err(717); }
        if args.get("Unit").is_some_and(|v| v != "REL_TIME") { return Err(710); }
        Ok(Self { spec, args, delivery })
    }

    fn response(spec: &Spec, values: Vec<String>) -> Response<Body> {
        if values.len() != arguments(spec.outputs).count() { return fault(501); }
        let fields = arguments(spec.outputs).zip(values).map(|((name, _), value)| {
            format!("<{name}>{}</{name}>", escape(&value))
        }).collect::<String>();
        envelope(StatusCode::OK, format!(r#"<u:{0}Response xmlns:u="{1}">{fields}</u:{0}Response>"#,
            spec.name, service_type(spec.service)))
    }
}

pub(super) fn escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        .replace('"', "&quot;").replace('\'', "&apos;")
}

fn envelope(status: StatusCode, body: String) -> Response<Body> {
    let xml = format!(r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="{ENVELOPE}" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>{body}</s:Body></s:Envelope>"#);
    Response::builder().status(status).header(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
        .header("EXT", "").body(Body::from(xml)).expect("static SOAP headers")
}

fn fault(code: Fault) -> Response<Body> {
    let description = match code {
        401 => "Invalid Action", 402 => "Invalid Args", 701 => "Transition not available",
        702 | 718 => "Invalid InstanceID", 706 => "Invalid connection reference",
        710 => "Seek mode not supported", 711 => "Illegal seek target",
        714 => "Illegal MIME-type", 716 => "Resource not found", 717 => "Play speed not supported",
        _ => "Action Failed",
    };
    envelope(StatusCode::INTERNAL_SERVER_ERROR, format!(r#"<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode><errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault>"#))
}

pub(super) async fn respond(
    service: &str, request: Request<Body>, delivery: &Delivery,
    execute: impl AsyncFnOnce(Call) -> Reply,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_XML).await else { return fault(402); };
    let Ok(xml) = std::str::from_utf8(&bytes) else { return fault(402); };
    let Some(action) = parts.headers.get("soapaction").and_then(|v| v.to_str().ok()) else { return fault(401); };
    let call = match Call::parse(service, action, xml, delivery.clone()) {
        Ok(call) => call,
        Err(code) => {
            log::debug!("DLNA receiver rejected {service} request during parsing: UPnP {code}");
            return fault(code);
        }
    };
    let spec = call.spec;
    match execute(call).await {
        Ok(output) => {
            if spec.name.starts_with("Set") || matches!(spec.action, Action::Play | Action::Stop | Action::Pause | Action::Seek) {
                log::debug!("DLNA receiver accepted {}", spec.name);
            }
            Call::response(spec, output)
        }
        Err(code) => {
            log::debug!("DLNA receiver rejected {}: UPnP {code}", spec.name);
            fault(code)
        }
    }
}
