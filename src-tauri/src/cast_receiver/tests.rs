use super::*;
use std::net::Ipv4Addr;
use tokio::net::UdpSocket;
use tokio::time::timeout;

impl Receiver {
    pub(crate) fn test_receiver(udn: &str) -> Self {
        let receiver = Self::default();
        receiver.state().device = Some(Device {
            enabled: true,
            name: "Soia".to_owned(),
            udn: udn.to_owned(),
        });
        receiver
    }

    pub(crate) fn test_sending(&self) -> bool {
        self.state().status().phase == "sending"
    }
}

#[test]
fn only_an_unset_preference_depends_on_platform() {
    let legacy: UiState = serde_json::from_str(r#"{"activePanel":"network"}"#).unwrap();
    for mut settings in [UiState::default(), legacy] {
        assert!(!Device::from_settings(&settings, false).enabled);
        assert!(Device::from_settings(&settings, true).enabled);
        for enabled in [true, false] {
            settings.cast_receiver_enabled = Some(enabled);
            for android in [true, false] {
                assert_eq!(Device::from_settings(&settings, android).enabled, enabled);
            }
        }
    }
}

#[test]
fn stable_identity_is_independent_of_name_and_platform() {
    let receiver = Receiver::default();
    let mut settings = UiState::default();
    let device = Device::from_settings(&settings, true);
    settings.cast_receiver_udn = Some(device.udn.clone());
    settings.cast_receiver_name = Some("  客厅  ".to_owned());
    receiver.state().device = Some(Device::from_settings(&settings, false));
    assert!(receiver.is_self(&device.udn.to_ascii_uppercase()));
    assert_eq!(receiver.state().status().device_name, "客厅");
    settings.cast_receiver_udn = None;
    let other = Device::from_settings(&settings, true);
    assert_eq!(other.name, "客厅");
    assert!(!receiver.is_self(&other.udn));
    assert!(!valid_name("a\nb"));
    assert!(!valid_name(&"x".repeat(65)));
}

#[test]
fn all_outbound_guards_must_end_before_rechecking_the_latest_preference() {
    let receiver = Receiver::default();
    let phase = || receiver.state().status().phase;
    assert_eq!(phase(), "settingsError");
    receiver.state().device = Some(Device::from_settings(&UiState::default(), true));
    assert_eq!(phase(), "background");
    receiver.update_platform(|p| p.visible = true);
    assert_eq!(phase(), "noNetwork");
    receiver.update_platform(|p| p.networks.push(Network::lan(Ipv4Addr::new(192, 168, 1, 5), 24).unwrap()));
    assert_eq!(receiver.state().blocked(), Some("starting"));
    receiver.state().playback_ready = true;
    assert_eq!(receiver.state().blocked(), None);
    receiver.update_platform(|p| p.locked = true);
    assert_eq!(phase(), "background");
    receiver.update_platform(|p| p.sleeping = true);
    receiver.update_platform(|p| p.locked = false);
    assert_eq!(phase(), "background");
    receiver.update_platform(|p| p.sleeping = false);
    receiver.update_platform(|p| p.hidden = true);
    assert_eq!(phase(), "background");
    receiver.update_platform(|p| p.hidden = false);
    let preparing = receiver.try_outbound().unwrap();
    let session = receiver.try_outbound().unwrap();
    drop(preparing);
    assert_eq!(phase(), "sending");
    assert!(receiver.state().status().enabled);
    let switching = receiver.try_outbound().unwrap();
    drop(session);
    assert_eq!(phase(), "sending");
    receiver.state().device.as_mut().unwrap().enabled = false;
    drop(switching);
    assert_eq!(phase(), "disabled");
    receiver.shutdown();
    receiver.update_platform(|p| p.visible = true);
    assert_eq!(phase(), "closed");
}

async fn search(socket: &UdpSocket, udn: &str) -> Vec<crate::casting::discovery::ssdp::SsdpResponse> {
    let request = format!("M-SEARCH * HTTP/1.1\r\nHOST: {}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {}\r\n\r\n",
        ssdp::GROUP, description::RENDERER);
    socket.send_to(request.as_bytes(), ssdp::GROUP).await.unwrap();
    let mut responses = Vec::new();
    let mut buf = [0; 4096];
    let _ = timeout(Duration::from_millis(1200), async {
        loop {
            let (len, origin) = socket.recv_from(&mut buf).await.unwrap();
            let reply = std::str::from_utf8(&buf[..len]).unwrap();
            if !reply.contains(udn) { continue; }
            let response = crate::casting::discovery::ssdp::parse_response(reply, origin).unwrap();
            let location = response.location.as_deref().unwrap();
            assert!(location.starts_with(&format!("http://{}:", origin.ip())));
            responses.push(response);
        }
    }).await;
    responses
}

async fn expect_notification(socket: &UdpSocket, udn: &str, kind: &str) {
    let mut buf = [0; 4096];
    let expected = format!("USN: {udn}::{}\r\n", description::RENDERER);
    timeout(Duration::from_secs(2), async {
        loop {
            let (len, _) = socket.recv_from(&mut buf).await.unwrap();
            let packet = String::from_utf8_lossy(&buf[..len]);
            if packet.contains(&expected) && packet.contains(&format!("NTS: ssdp:{kind}\r\n")) {
                return;
            }
        }
    }).await.unwrap();
}

#[tokio::test]
#[ignore = "requires local multicast on the IPv4 loopback interface and UDP 1900"]
async fn loopback_discovery_and_shutdown() {
    // Bypass the production LAN filter for this test only. Both ends send on lo0.
    let network = Network { ip: Ipv4Addr::LOCALHOST, prefix: 8 };
    let client = UdpSocket::from_std(ssdp::sender(network.ip).unwrap()).unwrap();
    let observer = ssdp::listener(network.ip).unwrap();
    let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(2)).build().unwrap();
    let receiver = Receiver::default();
    let device = Device::from_settings(&UiState::default(), true);
    receiver.state().device = Some(device.clone());
    receiver.update_platform(|p| {
        p.visible = true;
        p.networks.push(network);
    });
    let player = Arc::new(TestPlayer::default());
    let incoming = player.clone();
    let handler: control::Handler = Arc::new(move |network, peer, call| {
        let player = incoming.clone();
        Box::pin(async move { player.execute(network, peer, call) })
    });
    receiver.state().reconcile(&handler);
    assert!(receiver.state().servers.is_empty());
    receiver.state().playback_ready = true;
    let start = || {
        let mut state = receiver.state();
        state.reconcile(&handler);
        state.reconcile(&handler);
        assert_eq!(state.servers.len(), 1, "{:?}", state.network_error);
    };
    start();
    expect_notification(&observer, &device.udn, "alive").await;
    let found = search(&client, &device.udn).await;
    assert_eq!(found.len(), 1);
    for _ in 0..2 {
        assert_eq!(search(&client, &device.udn).await, found);
    }
    let adapter = crate::casting::DlnaRendererAdapter::new();
    let peer = adapter.discover_test_response(&http, found[0].clone()).await.unwrap();
    assert_eq!(peer.id, device.udn);
    assert_eq!(peer.name, device.name);
    assert!(peer.capabilities.play && peer.capabilities.seek && peer.capabilities.volume);
    let url = reqwest::Url::parse(found[0].location.as_ref().unwrap()).unwrap();
    let xml = http.get(url.clone()).send().await.unwrap().error_for_status().unwrap().text().await.unwrap();
    let doc = roxmltree::Document::parse(&xml).unwrap();
    assert!(doc.descendants().any(|n| n.has_tag_name("UDN") && n.text() == Some(&device.udn)));
    let services: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("SCPDURL")).collect();
    assert_eq!(services.len(), 3);
    for service in services {
        let path = url.join(service.text().unwrap()).unwrap();
        let xml = http.get(path).send().await.unwrap().error_for_status().unwrap().text().await.unwrap();
        assert!(roxmltree::Document::parse(&xml).unwrap().root_element().has_tag_name("scpd"));
    }
    use crate::casting::{CastProtocolAdapter, CastLoadGuard, CastMediaDescriptor, CastProtocolCommand as Cmd};
    use crate::protocol::CastPhaseDto;
    let session = adapter.connect(&peer).await.unwrap();
    let media = CastMediaDescriptor {
        url: "http://192.0.2.2/video.mp4?a=1&b=2".into(), title: Some("测试 & <1>".into()),
        mime_type: Some("video/mp4".into()), position: 12.0, duration: Some(90.0),
    };
    let result = adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().unwrap();
    assert_eq!(result.phase, CastPhaseDto::Buffering);
    player.ready(true);
    let status = adapter.status(&session).await.unwrap();
    assert_eq!(status.position, Some(12.0));
    assert!(!status.media_replaced);
    assert_eq!(status.phase, CastPhaseDto::Playing);
    let mut renamed = device.clone();
    renamed.name = "客厅 & <TV>".into();
    receiver.state().apply_device(renamed.clone());
    let xml = http.get(url.clone()).send().await.unwrap().error_for_status().unwrap().text().await.unwrap();
    let updated = roxmltree::Document::parse(&xml).unwrap();
    for (tag, value) in [("friendlyName", &renamed.name), ("UDN", &device.udn)] {
        assert!(updated.descendants().any(|n| n.has_tag_name(tag) && n.text() == Some(value)));
    }
    assert_eq!(adapter.command(&session, Cmd::Pause).await.unwrap().phase, CastPhaseDto::Paused);
    assert_eq!(adapter.command(&session, Cmd::Play).await.unwrap().phase, CastPhaseDto::Playing);
    assert_eq!(adapter.command(&session, Cmd::SeekAbsolute { position: 33.0 }).await.unwrap().position, Some(33.0));
    assert_eq!(adapter.command(&session, Cmd::SetVolume { volume: 38.0 }).await.unwrap().volume, Some(38.0));
    assert_eq!(adapter.command(&session, Cmd::Stop).await.unwrap().phase, CastPhaseDto::Stopped);
    crate::commands::casting::assert_receiver_autoplay(&adapter.status(&session).await.unwrap(), false);
    for reason in [0, 4] {
        adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().unwrap();
        player.ready(true);
        player.session.lock().unwrap().as_mut().unwrap().finish(reason, 90.0);
        *player.state.lock().unwrap() = Default::default();
        let sample = adapter.status(&session).await.unwrap();
        assert_eq!(sample.ended_naturally, reason == 0);
        crate::commands::casting::assert_receiver_autoplay(&sample, reason == 0);
    }
    // Exercise a real HTTP write and the sender's subsequent EOF detection.
    adapter.load(&session, &media, CastLoadGuard::UNGUARDED).await.unwrap().unwrap();
    player.ready(true);
    player.state.lock().unwrap().duration = 90.0;
    let signal = player.request_next().unwrap();
    let sample = adapter.status(&session).await.unwrap();
    assert_eq!(sample.position, Some(89.0));
    timeout(Duration::from_secs(1), signal.wait()).await.unwrap();
    assert_eq!(player.snapshot().position, 12.0);
    player.complete_next(&signal);
    assert!(adapter.status(&session).await.unwrap().ended_naturally);
    let sending = receiver.try_outbound().unwrap();
    expect_notification(&observer, &device.udn, "byebye").await;
    drop(observer);
    assert!(search(&client, &device.udn).await.is_empty());
    assert!(http.get(url).send().await.is_err());
    drop(sending);
    for _ in 0..10 {
        receiver.update_platform(|p| p.visible = false);
        assert!(!receiver.state().status().running);
        tokio::task::yield_now().await;
        receiver.update_platform(|p| p.visible = true);
        start();
    }
    receiver.update_platform(|p| p.networks.clear());
    assert_eq!(receiver.state().status().phase, "noNetwork");
    // Simulate a stale address from the previous interface. TEST-NET-1
    // is never selected by the production LAN filter.
    let stale = Network { ip: Ipv4Addr::new(192, 0, 2, 253), prefix: 24 };
    receiver.update_platform(|p| p.networks.push(stale));
    receiver.state().reconcile(&handler);
    let failed = receiver.state().status();
    assert_eq!(failed.phase, "error");
    assert!(failed.error.unwrap().contains("HTTP bind"));
    receiver.update_platform(|p| p.networks = vec![network]);
    start();
    assert!(receiver.state().status().error.is_none());
    let restored = search(&client, &device.udn).await;
    assert_eq!(restored.len(), 1);
    receiver.shutdown();
    tokio::task::yield_now().await;
    assert!(http.get(restored[0].location.as_deref().unwrap()).send().await.is_err());
}

use crate::protocol::{PlaybackCommandDto as Command, PlaybackSnapshotDto};
use transport::Player;

#[derive(Default)]
struct TestPlayer {
    session: Mutex<Option<transport::Session>>,
    state: Mutex<PlaybackSnapshotDto>,
    generation: std::sync::atomic::AtomicU64,
}

impl TestPlayer {
    fn execute(&self, network: Network, peer: Ipv4Addr, call: soap::Call) -> soap::Reply {
        let media = (call.action() == soap::Action::SetAVTransportURI)
            .then(|| transport::Media::parse(&call)).transpose()?;
        transport::execute(&mut self.session.lock().unwrap(), self, network, peer, call, media)
    }

    fn ready(&self, seekable: bool) {
        self.session.lock().unwrap().as_mut().unwrap().ready(self, seekable).unwrap();
    }

    fn request_next(&self) -> Option<Arc<soap::DeliveryReceipt>> {
        self.session.lock().unwrap().as_mut().unwrap().request_next(&self.snapshot())
    }

    fn complete_next(&self, receipt: &Arc<soap::DeliveryReceipt>) {
        self.session.lock().unwrap().as_mut().unwrap().complete_next(self, receipt);
    }
}

impl Player for TestPlayer {
    fn snapshot(&self) -> PlaybackSnapshotDto { self.state.lock().unwrap().clone() }
    fn busy(&self) -> bool { self.snapshot().playback_key.is_some() }

    fn load(&self, key: &str, media: &transport::Media, speed: f64) -> Result<(relay::Relay, u64), soap::Fault> {
        let mut state = self.state.lock().unwrap();
        state.playback_key = Some(key.into());
        state.title = Some(media.title.clone());
        state.speed = speed;
        state.is_playing = true;
        let generation = self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        relay::Relay::start(media.url.clone(), media.hls()).map(|relay| (relay, generation))
    }

    fn command(&self, command: Command) -> Result<(), soap::Fault> {
        let mut state = self.state.lock().unwrap();
        match command {
            Command::SetPaused { paused } => state.is_playing = !paused,
            Command::SeekAbsolute { position } => state.position = position,
            Command::SetVolume { volume } => state.volume = volume,
            Command::SetMuted { muted } => state.muted = muted,
            Command::SetSpeed { speed } => state.speed = speed,
            // Core clears the media identity and timeline but retains the mpv rate.
            Command::Stop => *state = PlaybackSnapshotDto { speed: state.speed, ..Default::default() },
            _ => panic!("unexpected command"),
        }
        Ok(())
    }
}

const OWNER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
const OTHER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 3);
const AV: &str = "AVTransport";
const RC: &str = "RenderingControl";
const CM: &str = "ConnectionManager";
const ID: &str = "<InstanceID>0</InstanceID>";

impl TestPlayer {
    async fn soap(&self, peer: Ipv4Addr, service: &str, action: &str, args: &str) -> Result<String, u16> {
        let delivery = soap::Delivery::default();
        let xml = self.prepare_reply(peer, service, action, args, &delivery).await?;
        delivery.sent();
        Ok(xml)
    }

    async fn prepare_reply(
        &self, peer: Ipv4Addr, service: &str, action: &str, args: &str, delivery: &soap::Delivery,
    ) -> Result<String, u16> {
        use axum::{body::{to_bytes, Body}, http::Request};
        let namespace = description::service_type(service);
        let xml = format!(r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action} xmlns:u="{namespace}">{args}</u:{action}></s:Body></s:Envelope>"#);
        let request = Request::post("/").header("SOAPAction", format!("\"{namespace}#{action}\""))
            .body(Body::from(xml)).unwrap();
        let network = Network { ip: Ipv4Addr::new(192, 0, 2, 1), prefix: 24 };
        let response = soap::respond(service, request, delivery, async |call| self.execute(network, peer, call)).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        let xml = String::from_utf8(body.to_vec()).unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        if status == 500 {
            assert!(!xml.contains("secret"));
            return Err(doc.descendants().find(|n| n.has_tag_name("errorCode")).unwrap().text().unwrap().parse().unwrap());
        }
        assert_eq!(status, 200);
        assert!(doc.descendants().any(|n| n.tag_name().name() == format!("{action}Response")));
        Ok(xml)
    }

    async fn av(&self, name: &str, extra: &str) -> Result<String, u16> {
        self.soap(OWNER, AV, name, &format!("{ID}{extra}")).await
    }

    async fn render(&self, name: &str, extra: &str) -> Result<String, u16> {
        self.soap(OWNER, RC, name, &format!("{ID}<Channel>Master</Channel>{extra}")).await
    }
}

const ITEM: &str = "<CurrentURI>http://192.0.2.9/v.mp4?a=1&amp;b=secret</CurrentURI>";
const SPEED: &str = "<Speed>1</Speed>";
const SEEK: &str = "<Unit>REL_TIME</Unit><Target>0:00:12.50</Target>";

async fn receiver_playing() -> TestPlayer {
    let player = TestPlayer::default();
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    player.ready(true);
    player.state.lock().unwrap().duration = 120.75;
    player.state.lock().unwrap().position = 30.0;
    player
}

#[tokio::test]
async fn receiver_next_only_reports_the_tail_to_the_owner_then_accepts_the_next_item() {
    let player = receiver_playing().await;
    player.command(Command::SetSpeed { speed: 1.5 }).unwrap();
    player.av("Pause", "").await.unwrap();
    let signal = player.request_next().unwrap();
    assert!(player.request_next().is_none());
    assert!(player.av("GetTransportInfo", "").await.unwrap().contains(">PLAYING<"));
    let other = player.soap(OTHER, AV, "GetPositionInfo", ID).await.unwrap();
    assert!(!other.contains("0:01:59"));
    assert!(timeout(Duration::from_millis(10), signal.wait()).await.is_err());
    let position = player.av("GetPositionInfo", "").await.unwrap();
    assert!(position.contains("<RelTime>0:01:59</RelTime><AbsTime>0:01:59</AbsTime>"));
    timeout(Duration::from_secs(1), signal.wait()).await.unwrap();
    assert_eq!(player.snapshot().position, 30.0);
    assert!(!player.snapshot().is_playing);
    player.complete_next(&signal);
    assert!(!player.busy());
    let stopped = player.av("GetTransportInfo", "").await.unwrap();
    assert!(stopped.contains(">STOPPED<") && stopped.contains(">OK<"));
    assert!(player.av("GetPositionInfo", "").await.unwrap().contains(">END_OF_MEDIA<"));
    player.av("Stop", "").await.unwrap();
    player.av("SetAVTransportURI", &ITEM.replace("v.mp4", "next.mp4")).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    player.ready(true);
    player.complete_next(&signal);
    assert!(player.snapshot().is_playing);
    assert_eq!(player.snapshot().speed, 1.5);
    assert!(player.av("GetPositionInfo", "").await.unwrap().contains("next.mp4"));
}

#[tokio::test]
async fn receiver_keeps_the_latest_local_speed_across_sender_transitions() {
    let player = receiver_playing().await;
    for (index, speed) in [1.25, 1.75, 0.75, 1.0].into_iter().enumerate() {
        player.command(Command::SetSpeed { speed }).unwrap();
        match index {
            0 => {
                // Actual EOF followed by the controller's cleanup Stop.
                player.session.lock().unwrap().as_mut().unwrap().finish(0, 120.0);
                player.command(Command::Stop).unwrap();
                player.av("Stop", "").await.unwrap();
            }
            1 => { player.av("Stop", "").await.unwrap(); }
            _ => {} // Direct URI replacement.
        }
        player.av("SetAVTransportURI", &ITEM.replace("v.mp4", &format!("{index}.mp4"))).await.unwrap();
        player.av("Play", SPEED).await.unwrap();
        player.ready(true);
        assert_eq!(player.snapshot().speed, speed);
        assert!(player.av("GetTransportInfo", "").await.unwrap().contains("<CurrentSpeed>1</CurrentSpeed>"));
    }
}

#[tokio::test]
async fn receiver_local_stop_between_items_clears_speed_but_preserves_eof() {
    let player = receiver_playing().await;
    player.command(Command::SetSpeed { speed: 1.5 }).unwrap();
    player.session.lock().unwrap().as_mut().unwrap().finish(0, 120.0);
    player.command(Command::Stop).unwrap();
    player.session.lock().unwrap().as_mut().unwrap().stop_locally(0.0);
    assert!(player.av("GetPositionInfo", "").await.unwrap().contains(">END_OF_MEDIA<"));
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    assert_eq!(player.snapshot().speed, 1.0);
}

#[tokio::test]
async fn receiver_starts_at_normal_speed_after_local_stop_or_controller_change() {
    let player = TestPlayer::default();
    player.command(Command::SetSpeed { speed: 2.0 }).unwrap();
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    assert_eq!(player.snapshot().speed, 1.0);
    player.ready(true);
    player.command(Command::SetSpeed { speed: 1.5 }).unwrap();
    player.command(Command::Stop).unwrap();
    player.session.lock().unwrap().as_mut().unwrap().stop_locally(120.0);
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    assert_eq!(player.snapshot().speed, 1.0);
    player.ready(true);
    player.command(Command::SetSpeed { speed: 1.75 }).unwrap();
    player.av("Stop", "").await.unwrap();
    player.soap(OTHER, AV, "SetAVTransportURI", &format!("{ID}{ITEM}")).await.unwrap();
    player.soap(OTHER, AV, "Play", &format!("{ID}{SPEED}")).await.unwrap();
    assert_eq!(player.snapshot().speed, 1.0);
}

#[tokio::test]
async fn receiver_next_uses_the_first_write_time_even_when_admission_is_delayed() {
    let timely = receiver_playing().await;
    let early = timely.request_next().unwrap();
    let second = soap::Delivery::default();
    timely.prepare_reply(OWNER, AV, "GetPositionInfo", ID, &second).await.unwrap();
    assert!(timely.av("GetPositionInfo", "").await.unwrap().contains("<RelTime>0:01:59</RelTime>"));
    early.wait().await;
    let sent = early.delivered_after().unwrap();

    // Another controller polls in time but the HTTP write itself is delayed.
    let delayed = receiver_playing().await;
    let late = delayed.request_next().unwrap();
    let reply = soap::Delivery::default();
    delayed.prepare_reply(OWNER, AV, "GetPositionInfo", ID, &reply).await.unwrap();
    late.wait().await;
    reply.sent();
    assert!(late.timed_out());
    assert!(late.delivered_after().is_none());
    assert!(delayed.av("GetPositionInfo", "").await.unwrap().contains("<RelTime>0:00:30</RelTime>"));
    delayed.complete_next(&late);
    assert!(delayed.snapshot().is_playing);

    // Both deadlines have passed by the time playback admission becomes available.
    assert!(early.elapsed() >= transport::NEXT_TIMEOUT);
    assert!(!early.timed_out());
    second.sent();
    assert!(timely.av("GetPositionInfo", "").await.unwrap().contains("<RelTime>0:01:59</RelTime>"));
    assert_eq!(early.delivered_after(), Some(sent));
    timely.complete_next(&early);
    assert!(!timely.busy());
    assert!(timely.av("GetPositionInfo", "").await.unwrap().contains(">END_OF_MEDIA<"));
}

#[tokio::test]
async fn receiver_next_timeout_and_late_delivery_cannot_stop_playback() {
    let player = receiver_playing().await;
    let old = player.request_next().unwrap();
    let abandoned = soap::Delivery::default();
    player.prepare_reply(OWNER, AV, "GetPositionInfo", ID, &abandoned).await.unwrap();
    player.complete_next(&old);
    assert!(player.av("GetPositionInfo", "").await.unwrap().contains("<RelTime>0:00:30</RelTime>"));
    let signal = player.request_next().unwrap();
    abandoned.sent();
    player.complete_next(&old);
    assert!(player.snapshot().is_playing);
    let after_seek = soap::Delivery::default();
    player.prepare_reply(OWNER, AV, "GetPositionInfo", ID, &after_seek).await.unwrap();
    player.av("Seek", SEEK).await.unwrap();
    after_seek.sent();
    player.complete_next(&signal);
    assert_eq!(player.snapshot().position, 12.5);
    let signal = player.request_next().unwrap();
    player.av("Stop", "").await.unwrap();
    player.complete_next(&signal);
    assert!(player.av("GetPositionInfo", "").await.unwrap().contains("<AbsTime>NOT_IMPLEMENTED</AbsTime>"));
}

#[tokio::test]
async fn receiver_next_capability_tracks_readiness_duration_and_live_changes() {
    let player = TestPlayer::default();
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    let publisher = crate::core::state::PlaybackStatePublisher::new();
    let key = player.snapshot().playback_key.unwrap();
    let navigation = || player.session.lock().unwrap().as_ref().unwrap().navigation();
    let loading = publisher.update(|s| {
        s.set_source(&key, None);
        s.duration = 120.0;
        s.receiver_navigation = navigation();
    });
    assert!(!loading.receiver_can_next);
    player.ready(true);
    assert!(publisher.update(|s| s.receiver_navigation = navigation()).receiver_can_next);
    assert!(!publisher.update(|s| s.source_loading = true).receiver_can_next);
    assert!(!publisher.update(|s| {
        s.source_loading = false;
        s.duration = 0.0;
    }).receiver_can_next);
    assert!(publisher.update(|s| s.duration = 120.0).receiver_can_next);
    // A live stream can expose a positive DVR window after the initial load.
    player.session.lock().unwrap().as_ref().unwrap().set_live_for_test();
    let live = publisher.update(|s| s.position = 30.0);
    assert_eq!(live.duration, 120.0);
    assert!(!live.receiver_can_next);
    assert!(!publisher.update(|s| s.set_source("local.mp4", None)).receiver_can_next);
}

#[tokio::test]
async fn receiver_next_rejects_loading_unknown_duration_and_live_media() {
    let player = TestPlayer::default();
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    player.state.lock().unwrap().duration = 120.0;
    assert!(player.request_next().is_none());
    player.ready(true);
    for duration in [0.0, f64::NAN, f64::INFINITY] {
        player.state.lock().unwrap().duration = duration;
        assert!(player.request_next().is_none());
    }
    player.state.lock().unwrap().duration = 120.0;
    player.session.lock().unwrap().as_ref().unwrap().set_live_for_test();
    assert!(player.request_next().is_none());
    assert!(player.snapshot().is_playing);
}

#[tokio::test]
async fn soap_round_trips_didl_and_tracks_the_local_player() {
    let player = TestPlayer::default();
    let didl = r#"<DIDL-Lite xmlns:dc="urn:dc"><item><dc:title>电影 &amp; 音乐</dc:title><res duration="0:01:07.500" protocolInfo="http-get:*:video/mp4:*">http://192.0.2.9/v.mp4?a=1&amp;b=secret</res></item></DIDL-Lite>"#;
    let args = format!("{ITEM}<CurrentURIMetaData>{}</CurrentURIMetaData>", soap::escape(didl));
    player.av("SetAVTransportURI", &args).await.unwrap();
    assert!(!player.busy());
    assert!(player.av("GetTransportInfo", "").await.unwrap().contains(">STOPPED<"));
    let info = player.av("GetMediaInfo", "").await.unwrap();
    assert!(info.contains(ITEM) && info.contains(&soap::escape(didl)) && info.contains(">0:01:07<"));
    player.av("Play", SPEED).await.unwrap();
    assert_eq!(player.snapshot().title.as_deref(), Some("电影 & 音乐"));
    assert!(player.av("GetTransportInfo", "").await.unwrap().contains(">TRANSITIONING<"));
    player.av("Seek", SEEK).await.unwrap();
    player.av("Pause", "").await.unwrap();
    assert_eq!(player.snapshot().position, 0.0);
    player.ready(true);
    assert_eq!(player.snapshot().position, 12.5);
    assert!(player.av("GetTransportInfo", "").await.unwrap().contains(">PAUSED_PLAYBACK<"));
    assert!(player.av("GetCurrentTransportActions", "").await.unwrap().contains("Seek"));
    player.render("SetVolume", "<DesiredVolume>43</DesiredVolume>").await.unwrap();
    for (value, expected) in [("true", "1"), ("0", "0")] {
        player.render("SetMute", &format!("<DesiredMute>{value}</DesiredMute>")).await.unwrap();
        assert!(player.render("GetMute", "").await.unwrap().contains(&format!(">{expected}<")));
        assert!(player.render("GetVolume", "").await.unwrap().contains(">43<"));
    }
    {
        let mut state = player.state.lock().unwrap();
        state.volume = 57.0;
        state.position = 42.5;
        state.duration = 72.0;
        state.is_playing = true;
    }
    let position = player.av("GetPositionInfo", "").await.unwrap();
    assert!(position.contains(">0:00:42<") && position.contains(">0:01:12<"));
    assert!(player.av("GetTransportInfo", "").await.unwrap().contains(">PLAYING<"));
    assert!(player.render("GetVolume", "").await.unwrap().contains(">57<"));
    assert!(player.av("GetTransportSettings", "").await.unwrap().contains("NORMAL"));
    assert!(player.av("GetDeviceCapabilities", "").await.unwrap().contains("NETWORK"));
    let protocols = player.soap(OWNER, CM, "GetProtocolInfo", "").await.unwrap();
    for mime in ["audio/mpeg", "video/x-flv", "video/flv"] {
        assert!(protocols.contains(&format!("http-get:*:{mime}:*")));
    }
    player.soap(OWNER, CM, "GetCurrentConnectionIDs", "").await.unwrap();
    assert!(player.soap(OWNER, CM, "GetCurrentConnectionInfo", "<ConnectionID>0</ConnectionID>").await.unwrap().contains("video/mp4"));
    player.av("Stop", "").await.unwrap();
    assert!(!player.busy());
}

#[tokio::test]
async fn rejects_invalid_soap_without_mutation_and_keeps_uri_private() {
    let player = TestPlayer::default();
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    player.ready(false);
    let key = player.snapshot().playback_key;
    for (action, extra, code) in [
        ("Play", "<Speed>2</Speed>", 717), ("NoSuchAction", "", 401),
        ("Stop", ID, 402), ("Seek", "<Unit>REL_TIME</Unit><Target>0:60:00</Target>", 711),
        ("Seek", SEEK, 710), ("Seek", "<Unit>TRACK_NR</Unit><Target>1</Target>", 710),
        ("SetAVTransportURI", "<CurrentURI>file:///tmp/secret</CurrentURI>", 716),
        ("SetAVTransportURI", "<CurrentURI>http://127.0.0.1/secret</CurrentURI>", 716),
        ("SetAVTransportURI", "<CurrentURI>http://192.0.2.9/</CurrentURI><CurrentURIMetaData>bad</CurrentURIMetaData>", 402),
    ] {
        assert_eq!(player.av(action, extra).await, Err(code));
    }
    assert_eq!(player.av("Stop", &" ".repeat(65536)).await, Err(402));
    assert_eq!(player.soap(OWNER, AV, "Stop", "<InstanceID>3</InstanceID>").await, Err(718));
    assert_eq!(player.render("SetVolume", "<DesiredVolume>101</DesiredVolume>").await, Err(402));
    assert_eq!(player.render("SetMute", "<DesiredMute>secret</DesiredMute>").await, Err(402));
    assert_eq!(player.soap(OTHER, AV, "Stop", ID).await, Err(701));
    assert_eq!(player.soap(OTHER, AV, "SetAVTransportURI", &format!("{ID}{ITEM}")).await, Err(701));
    assert_eq!(player.soap(OTHER, RC, "SetMute", &format!("{ID}<Channel>Master</Channel><DesiredMute>1</DesiredMute>")).await, Err(701));
    for query in ["GetPositionInfo", "GetMediaInfo"] {
        assert!(!player.soap(OTHER, AV, query, ID).await.unwrap().contains("secret"));
        assert!(player.av(query, "").await.unwrap().contains("secret"));
    }
    assert!(player.snapshot().is_playing && !player.snapshot().muted);
    assert_eq!(player.snapshot().playback_key, key);
    assert!(!player.av("GetCurrentTransportActions", "").await.unwrap().contains("Seek"));
    assert!(player.av("GetPositionInfo", "").await.unwrap().contains("<TrackDuration>0:00:00</TrackDuration>"));
    player.state.lock().unwrap().playback_key = Some("local.mp4".into());
    assert_eq!(player.av("Stop", "").await, Err(701));
    assert_eq!(player.av("SetAVTransportURI", ITEM).await, Err(701));
    assert_eq!(player.snapshot().playback_key.as_deref(), Some("local.mp4"));
}

#[test]
fn rejects_dtd_and_spoofed_actions() {
    assert!(soap::document(r#"<!DOCTYPE a [<!ENTITY test "bad">]><a>&test;</a>"#).is_err());
    let header = "urn:schemas-upnp-org:service:AVTransport:1#Stop";
    assert!(matches!(soap::Call::parse(RC, header, "", Default::default()), Err(401)));
    let xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:Play xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"/></s:Body></s:Envelope>"#;
    assert!(matches!(soap::Call::parse(AV, header, xml, Default::default()), Err(401)));
}

#[tokio::test]
async fn end_reason_and_last_duration_survive_mpv_becoming_idle() {
    for (reason, status, position) in [(0, "OK", "0:00:50"), (4, "ERROR_OCCURRED", "0:00:00")] {
        let player = TestPlayer::default();
        player.av("SetAVTransportURI", ITEM).await.unwrap();
        player.av("Play", SPEED).await.unwrap();
        player.ready(true);
        player.session.lock().unwrap().as_mut().unwrap().finish(reason, 50.0);
        *player.state.lock().unwrap() = Default::default();
        let transport = player.av("GetTransportInfo", "").await.unwrap();
        assert!(transport.contains(">STOPPED<") && transport.contains(&format!(">{status}<")));
        let info = player.av("GetPositionInfo", "").await.unwrap();
        assert!(info.contains("<TrackDuration>0:00:50</TrackDuration>"));
        assert!(info.contains(&format!("<RelTime>{position}</RelTime>")));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[tokio::test]
async fn receiver_poll_logs_capture_the_tail_and_distinguish_stop_after_eof() {
    // Isolate the process-wide logger and exercise the real SOAP responses.
    const CHILD: &str = "SOIA_TEST_RECEIVER_POLL_LOG";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["receiver_poll_logs_capture_the_tail_and_distinguish_stop_after_eof", "--nocapture"])
            .env(CHILD, "1").env("RUST_LOG", "soia_lib::cast_receiver=debug").output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        for action in ["GetTransportInfo", "GetPositionInfo"] {
            assert!(!log.contains(&format!("{action} generation=1 poll=2 ")), "{log}");
            for poll in [1, 3, 4, 5, 6] {
                assert!(log.contains(&format!("{action} generation=1 poll={poll} ")), "{log}");
            }
        }
        for expected in [
            "state=PLAYING status=OK", "TrackDuration=0:02:00 RelTime=0:01:58 AbsTime=0:01:58",
            "finish generation=1 reason=0 result=Natural active=true",
            "state=STOPPED status=OK", "RelTime=0:02:00 AbsTime=END_OF_MEDIA",
            "finish generation=1 reason=2 result=Stopped active=false",
            "RelTime=NOT_IMPLEMENTED AbsTime=NOT_IMPLEMENTED",
        ] {
            assert!(log.contains(expected), "{log}");
        }
        assert!(!log.contains("secret") && !log.contains("192.0.2.9") && !log.contains("DIDL-Lite"));
        return;
    }

    crate::logging::init();
    let player = TestPlayer::default();
    let metadata = soap::escape("<DIDL-Lite><item><title>secret</title></item></DIDL-Lite>");
    player.av("SetAVTransportURI", &format!("{ITEM}<CurrentURIMetaData>{metadata}</CurrentURIMetaData>")).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    player.ready(true);
    let poll = async || {
        player.av("GetTransportInfo", "").await.unwrap();
        player.av("GetPositionInfo", "").await.unwrap();
    };
    player.state.lock().unwrap().duration = 120.0;
    for position in [5.0, 6.0, 117.0, 118.0] {
        player.state.lock().unwrap().position = position;
        poll().await;
    }
    player.session.lock().unwrap().as_mut().unwrap().finish(0, 120.0);
    *player.state.lock().unwrap() = Default::default();
    poll().await;
    player.av("Stop", "").await.unwrap();
    poll().await;
    log::logger().flush();
}

#[tokio::test]
async fn bilibili_set_uri_ignores_vendor_fields_without_relaxing_other_actions() {
    let player = TestPlayer::default();
    let didl = r#"<DIDL-Lite><item><title>测试视频</title><res protocolInfo="http-get:*:video/mp4:*">http://192.0.2.9/v.mp4?a=1&amp;b=secret</res></item></DIDL-Lite>"#;
    let item = format!("{ITEM}<CurrentURIMetaData>{}</CurrentURIMetaData>", soap::escape(didl));
    let extra = "<SourceId></SourceId><ExtendData/>";
    player.av("SetAVTransportURI", &format!("{item}{extra}")).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    player.ready(true);
    assert_eq!(player.snapshot().title.as_deref(), Some("测试视频"));
    assert!(player.av("GetTransportInfo", "").await.unwrap().contains(">PLAYING<"));
    assert!(player.av("GetMediaInfo", "").await.unwrap().contains(ITEM));
    let key = player.snapshot().playback_key;
    for bad in ["<SourceId/><SourceId/>", "<ExtendData><option/></ExtendData>", "<Unexpected/>"] {
        assert_eq!(player.av("SetAVTransportURI", &format!("{item}{bad}")).await, Err(402));
    }
    assert_eq!(player.av("SetAVTransportURI", &format!("<CurrentURI>file:///test</CurrentURI>{extra}")).await, Err(716));
    assert_eq!(player.av("Stop", extra).await, Err(402));
    assert_eq!(player.snapshot().playback_key, key);
}

#[tokio::test]
async fn cast_receiver_replacements_reject_late_ready_and_end_and_preserve_local_playback() {
    let player = TestPlayer::default();
    let mut obsolete = Vec::new();
    for name in ["A", "B", "C"] {
        player.av("SetAVTransportURI", &ITEM.replace("v.mp4", name)).await.unwrap();
        player.av("Play", SPEED).await.unwrap();
        if name != "C" {
            player.av("Seek", SEEK).await.unwrap();
            player.av("Pause", "").await.unwrap();
            let session = player.session.lock().unwrap();
            let s = session.as_ref().unwrap();
            obsolete.push((s.generation, s.key.clone()));
        }
    }
    {
        let mut session = player.session.lock().unwrap();
        let s = session.as_mut().unwrap();
        for (generation, key) in obsolete {
            assert!(!s.matches(generation, &key));
            assert!(!s.matches(generation, &s.key));
            assert!(!s.matches(s.generation, &key));
        }
    }
    player.ready(true);
    assert_eq!(player.snapshot().position, 0.0);
    assert!(player.snapshot().is_playing);
    assert!(player.av("GetPositionInfo", "").await.unwrap().contains("/C?"));
    let local = PlaybackSnapshotDto { playback_key: Some("local.mp4".into()), position: 22.0, ..Default::default() };
    *player.state.lock().unwrap() = local.clone();
    assert_eq!(player.av("Stop", "").await, Err(701));
    assert_eq!(player.av("Seek", SEEK).await, Err(701));
    assert_eq!(player.snapshot().playback_key, local.playback_key);
    assert_eq!(player.snapshot().position, 22.0);
}

#[tokio::test]
async fn cast_receiver_reserves_pending_and_loading_then_invalidates_both_on_background() {
    for active in [false, true] {
        let receiver = Receiver::test_receiver("uuid:own");
        let player = TestPlayer::default();
        player.av("SetAVTransportURI", ITEM).await.unwrap();
        if active {
            player.av("Play", SPEED).await.unwrap();
            player.av("Seek", SEEK).await.unwrap();
            player.av("Pause", "").await.unwrap();
        }
        assert_eq!(player.soap(OTHER, AV, "SetAVTransportURI", &format!("{ID}{ITEM}")).await, Err(701));
        receiver.state().session = player.session.lock().unwrap().take();
        assert!(receiver.try_outbound().is_none());
        let service = crate::casting::CastingService::new(crate::casting::fixture::adapters())
            .with_local_receiver(receiver.clone());
        let devices = service.discover().await.unwrap();
        assert_eq!(devices.len(), 2);
        for device in &devices {
            let result = service.connect_and_load_with(&device.id, |_, _| panic!("unexpected handoff")).await;
            assert_eq!(result.unwrap_err().code, crate::protocol::CastErrorCodeDto::LoadFailed);
            assert!(service.current_snapshot().session_id.is_none());
        }
        receiver.update_platform(|p| p.visible = false);
        assert!(receiver.state().session.is_none());
        assert_eq!(receiver.state().retired.take().is_some(), active);
        for device in devices {
            let media = crate::casting::CastMediaDescriptor {
                url: "http://192.0.2.2/clip.mp4".into(), title: None, mime_type: None,
                position: 0.0, duration: Some(60.0),
            };
            service.connect_and_load(&device.id, media).await.unwrap();
            assert!(receiver.test_sending());
            service.disconnect().await.unwrap();
        }
        receiver.shutdown();
        assert!(receiver.try_outbound().is_none());
    }
}

#[tokio::test]
async fn cast_receiver_stop_while_loading_cancels_both_deferred_commands() {
    let player = TestPlayer::default();
    player.av("SetAVTransportURI", ITEM).await.unwrap();
    player.av("Play", SPEED).await.unwrap();
    player.av("Seek", SEEK).await.unwrap();
    player.av("Pause", "").await.unwrap();
    player.av("Stop", "").await.unwrap();
    player.ready(true);
    assert!(!player.busy());
    player.av("Play", SPEED).await.unwrap();
    player.ready(true);
    assert!(player.snapshot().is_playing);
    assert_eq!(player.snapshot().position, 0.0);
}

#[tokio::test]
async fn cast_receiver_lifecycle_loss_drops_the_relay_and_retires_only_the_inbound_key() {
    for cause in ["hidden", "locked", "sleep", "surface", "network", "disabled", "exit"] {
        let receiver = Receiver::test_receiver("uuid:lifecycle");
        let player = TestPlayer::default();
        player.av("SetAVTransportURI", ITEM).await.unwrap();
        player.av("Play", SPEED).await.unwrap();
        player.av("Seek", SEEK).await.unwrap();
        let network = Network { ip: Ipv4Addr::new(192, 0, 2, 1), prefix: 24 };
        let revision = {
            let mut state = receiver.state();
            state.playback_ready = true;
            state.platform.visible = true;
            state.platform.networks.push(network);
            state.session = player.session.lock().unwrap().take();
            assert!(state.blocked().is_none());
            state.revision
        };
        match cause {
            "disabled" => receiver.state().apply_device(Device::from_settings(&UiState::default(), false)),
            "exit" => receiver.shutdown(),
            _ => receiver.update_platform(|p| match cause {
                "hidden" => p.hidden = true,
                "locked" => p.locked = true,
                "sleep" => p.sleeping = true,
                "surface" => p.visible = false,
                "network" => p.networks.clear(),
                _ => unreachable!(),
            }),
        }
        let mut state = receiver.state();
        assert!(state.blocked().is_some(), "{cause}");
        assert_ne!(state.revision, revision, "{cause}");
        assert!(state.session.is_none(), "{cause}");
        assert_eq!(state.retired.take(), player.snapshot().playback_key, "{cause}");
        state.retire_unavailable();
        assert!(state.retired.is_none());
    }
}
