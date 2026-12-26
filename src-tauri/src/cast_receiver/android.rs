use super::{Network, Receiver, Shared};
use jni::objects::{JObject, JString};
use jni::sys::{jboolean, jint, jlong};
use jni::JNIEnv;
use std::sync::{Arc, Mutex, Weak};

// Wry may start the Activity before Rust finishes setting up the player.
// Preserve the latest observation and ignore late callbacks from its predecessor.
struct Bridge {
    owner: jlong,
    visible: bool,
    network: Option<Network>,
    receiver: Weak<Shared>,
    notified: Option<(jlong, bool)>,
}

static BRIDGE: Mutex<Bridge> = Mutex::new(Bridge {
    owner: 0,
    visible: false,
    network: None,
    receiver: Weak::new(),
    notified: None,
});

impl Bridge {
    fn publish(&self) {
        if let Some(shared) = self.receiver.upgrade() {
            Receiver(shared).update_platform(|p| {
                p.visible = self.visible;
                p.networks = self.network.into_iter().collect();
            });
        }
    }
}

pub(super) fn install(receiver: &Receiver) {
    let mut bridge = BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    bridge.receiver = Arc::downgrade(&receiver.0);
    bridge.publish();
}

#[no_mangle]
pub extern "system" fn Java_com_soia_player_MainActivity_nativeReceiverNetwork(
    mut env: JNIEnv<'_>, _activity: JObject<'_>, owner: jlong,
    visible: jboolean, address: JString<'_>, prefix: jint,
) {
    let mut bridge = BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
    if owner < bridge.owner { return; }
    bridge.owner = owner;
    bridge.visible = visible != 0;
    bridge.network = env.get_string(&address).ok()
        .and_then(|s| s.to_str().ok()?.parse().ok())
        .and_then(|ip| Network::lan(ip, prefix.try_into().ok()?));
    // Even a pause/resume within one worker iteration must renew the
    // listening acknowledgement. Kotlin releases immediately on pause.
    if !bridge.visible || bridge.network.is_none() { bridge.notified = None; }
    bridge.publish();
}

pub(super) fn sync_lock() {
    let (owner, active) = {
        let mut bridge = BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
        if !bridge.visible || bridge.network.is_none() { return; }
        let Some(shared) = bridge.receiver.upgrade() else { return; };
        let active = !Receiver(shared).state().servers.is_empty();
        let next = (bridge.owner, active);
        if bridge.notified == Some(next) { return; }
        bridge.notified = Some(next);
        next
    };
    tauri::wry::prelude::dispatch(move |env, activity, _| {
        if let Err(error) = env.call_method(activity, "setReceiverListening", "(JZ)V", &[owner.into(), active.into()]) {
            let _ = env.exception_clear();
            BRIDGE.lock().unwrap_or_else(|p| p.into_inner()).notified = None;
            log::warn!("Cannot update DLNA multicast lock: {error}");
        }
    });
}
