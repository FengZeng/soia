use mdns_sd::{ServiceDaemon, ServiceEvent};
use serde::Serialize;
use std::time::{Duration, Instant};

const TYPE: &str = "_ytresolver._tcp.local.";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Found {
    pub(super) instance_id: String,
    name: String,
    pub(super) address: String,
    pub(super) auth: String,
}

fn browse() -> Result<Vec<Found>, String> {
    let fail = |_| "resolver:discovery".to_string();
    #[cfg(target_os = "android")]
    let _multicast = super::android::Multicast::acquire();
    let daemon = ServiceDaemon::new().map_err(fail)?;
    daemon.disable_interface(mdns_sd::IfKind::IPv6).map_err(fail)?;
    let events = daemon.browse(TYPE).map_err(fail)?;
    let until = Instant::now() + Duration::from_millis(2400);
    let mut found = Vec::<Found>::new();
    while let Ok(event) = events.recv_timeout(until.saturating_duration_since(Instant::now())) {
        if Instant::now() >= until { break; }
        let ServiceEvent::ServiceResolved(info) = event else { continue; };
        let get = |key: &str| info.get_property_val_str(key).unwrap_or("");
        let (id, auth) = (get("id"), get("auth"));
        if get("api") != "1" || !matches!(auth, "token" | "none")
            || uuid::Uuid::parse_str(id).is_err() || info.get_port() == 0 {
            continue;
        }
        let Some(ip) = info.get_addresses_v4().into_iter().filter(|ip| ip.is_private()).min() else { continue; };
        let address = match get("tls") {
            "0" => format!("http://{ip}:{}", info.get_port()),
            "1" => format!("https://{}:{}", info.get_hostname().trim_end_matches('.'), info.get_port()),
            _ => continue,
        };
        if found.iter().any(|f| f.address == address && f.instance_id == id && f.auth == auth) { continue; }
        found.push(Found {
            name: info.get_fullname().trim_end_matches(TYPE).trim_end_matches('.').to_string(),
            instance_id: id.to_string(), address, auth: auth.to_string(),
        });
    }
    let _ = daemon.stop_browse(TYPE);
    let _ = daemon.shutdown();
    if found.iter().enumerate().any(|(i, a)| found[..i].iter().any(|b|
        a.instance_id == b.instance_id || a.address == b.address)) {
        return Err("resolver:identity".into());
    }
    found.sort_by(|a,b| a.name.cmp(&b.name));
    Ok(found)
}

#[tauri::command]
pub(crate) async fn discover_resolvers() -> Result<Vec<Found>, String> {
    tauri::async_runtime::spawn_blocking(browse).await.map_err(|_| "resolver:discovery".to_string())?
}
