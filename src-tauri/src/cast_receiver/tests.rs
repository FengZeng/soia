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
    assert_eq!(phase(), "starting");
    receiver.update_platform(|p| p.locked = true);
    assert_eq!(phase(), "background");
    receiver.update_platform(|p| p.sleeping = true);
    receiver.update_platform(|p| p.locked = false);
    assert_eq!(phase(), "background");
    receiver.update_platform(|p| p.sleeping = false);
    receiver.update_platform(|p| p.hidden = true);
    assert_eq!(phase(), "background");
    receiver.update_platform(|p| p.hidden = false);
    let preparing = receiver.outbound();
    let session = receiver.outbound();
    drop(preparing);
    assert_eq!(phase(), "sending");
    assert!(receiver.state().status().enabled);
    let switching = receiver.outbound();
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
    let start = || {
        let mut state = receiver.state();
        state.reconcile();
        state.reconcile();
        assert_eq!(state.servers.len(), 1, "{:?}", state.network_error);
    };
    start();
    expect_notification(&observer, &device.udn, "alive").await;
    let found = search(&client, &device.udn).await;
    assert_eq!(found.len(), 1);
    for _ in 0..2 {
        assert_eq!(search(&client, &device.udn).await, found);
    }
    let peer = crate::casting::DlnaRendererAdapter::discover_test_response(&http, found[0].clone()).await.unwrap();
    assert_eq!(peer.id, device.udn);
    assert_eq!(peer.name, device.name);
    assert!(!peer.capabilities.play);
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
    let sending = receiver.outbound();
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
    receiver.state().reconcile();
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
