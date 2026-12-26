use super::{Network, Receiver};
use crate::network::local_address::is_virtual_interface;
use tauri::{AppHandle, Manager};

pub(super) fn refresh(receiver: &Receiver, app: &AppHandle) {
    // Do not hold a receiver lock across Tauri calls to the window thread.
    let visible = app.get_webview_window(crate::MAIN_WINDOW_LABEL).is_some_and(|window| {
        window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(true)
    });
    let mut networks = Vec::new();
    if visible {
        match if_addrs::get_if_addrs() {
            Ok(interfaces) => {
                for interface in interfaces {
                    if is_virtual_interface(&interface.name) || !interface.is_oper_up() { continue; }
                    if let if_addrs::IfAddr::V4(address) = interface.addr {
                        networks.extend(Network::lan(address.ip, address.prefixlen));
                    }
                }
            }
            Err(error) => log::warn!("DLNA network interfaces unavailable: {error}"),
        }
        networks.sort_unstable();
        networks.dedup();
    }
    let mut state = receiver.state();
    state.platform.visible = visible;
    state.platform.networks = networks;
}

#[cfg(target_os = "macos")]
pub(super) fn install(_app: &AppHandle, receiver: &Receiver) {
    use block2::RcBlock;
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceWillSleepNotification};
    use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSString};
    use std::sync::Arc;

    // Registration lasts for the main application. Centers retain the blocks,
    // which only have weak references to the receiver.
    let observe = |center: &NSNotificationCenter, name: &NSString, update: fn(&Receiver)| {
        let weak = Arc::downgrade(&receiver.0);
        let block = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
            if let Some(inner) = weak.upgrade() { update(&Receiver(inner)); }
        });
        unsafe {
            let _ = center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block);
        }
    };
    unsafe {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        observe(&center, NSWorkspaceWillSleepNotification, |r| r.update_platform(|p| p.sleeping = true));
        observe(&center, NSWorkspaceDidWakeNotification, |r| r.update_platform(|p| p.sleeping = false));
    }
    let center = NSDistributedNotificationCenter::defaultCenter();
    observe(&center, &NSString::from_str("com.apple.screenIsLocked"), |r| r.update_platform(|p| p.locked = true));
    observe(&center, &NSString::from_str("com.apple.screenIsUnlocked"), |r| r.update_platform(|p| p.locked = false));
    let local = NSNotificationCenter::defaultCenter();
    observe(&local, &NSString::from_str("NSApplicationDidHideNotification"), |r| r.update_platform(|p| p.hidden = true));
    observe(&local, &NSString::from_str("NSApplicationDidUnhideNotification"), |r| r.update_platform(|p| p.hidden = false));
    for name in ["NSWindowDidMiniaturizeNotification", "NSWindowDidDeminiaturizeNotification"] {
        observe(&local, &NSString::from_str(name), Receiver::refresh);
    }
}

#[cfg(target_os = "windows")]
pub(super) fn install(app: &AppHandle, receiver: &Receiver) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
    };
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    unsafe extern "system" fn events(
        hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, id: usize, data: usize,
    ) -> LRESULT {
        // The main window owns this allocation until WM_NCDESTROY.
        let receiver = &*(data as *const Receiver);
        match (msg, wparam as u32) {
            (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK) => receiver.update_platform(|p| p.locked = true),
            (WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK) => receiver.update_platform(|p| p.locked = false),
            (WM_POWERBROADCAST, PBT_APMSUSPEND) => receiver.update_platform(|p| p.sleeping = true),
            (WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) =>
                receiver.update_platform(|p| p.sleeping = false),
            (WM_SHOWWINDOW | WM_SIZE, _) => receiver.refresh(),
            (WM_NCDESTROY, _) => {
                WTSUnRegisterSessionNotification(hwnd);
                RemoveWindowSubclass(hwnd, Some(events), id);
                drop(Box::from_raw(data as *mut Receiver));
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }

    let Some(window) = app.get_webview_window(crate::MAIN_WINDOW_LABEL) else { return; };
    let Ok(hwnd) = window.hwnd() else { return; };
    unsafe {
        let data = Box::into_raw(Box::new(receiver.clone()));
        if SetWindowSubclass(hwnd.0, Some(events), 1, data as usize) == 0 {
            drop(Box::from_raw(data));
            log::warn!("DLNA window notifications unavailable");
        } else if WTSRegisterSessionNotification(hwnd.0, NOTIFY_FOR_THIS_SESSION) == 0 {
            log::warn!("DLNA session notifications unavailable");
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct Subscriptions(std::sync::Mutex<Vec<(gio::DBusConnection, gio::SignalSubscriptionId)>>);

#[cfg(target_os = "linux")]
impl Drop for Subscriptions {
    fn drop(&mut self) {
        for (bus, id) in self.0.get_mut().unwrap_or_else(|p| p.into_inner()).drain(..) {
            bus.signal_unsubscribe(id);
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn install(_app: &AppHandle, receiver: &Receiver) {
    use gio::{BusType, Cancellable, DBusSignalFlags};

    // Subscribe on GTK's main context. Each desktop exports a different screen
    // saver name. System sleep notifications come from logind.
    let subscribe = |bus, sender: &'static str, interface: &'static str, signal: &'static str| {
        let weak = std::sync::Arc::downgrade(&receiver.0);
        gio::bus_get(bus, None::<&Cancellable>, move |result| {
            let Ok(connection) = result else {
                log::warn!("DLNA session bus unavailable for {sender}");
                return;
            };
            let Some(shared) = weak.upgrade() else { return; };
            let id = connection.signal_subscribe(
                Some(sender), Some(interface), Some(signal), None, None, DBusSignalFlags::NONE,
                move |_, _, _, _, _, params| {
                    let Some(inner) = weak.upgrade() else { return; };
                    if let Some((value,)) = params.get::<(bool,)>() {
                        Receiver(inner).update_platform(|p| {
                            if signal == "PrepareForSleep" { p.sleeping = value; } else { p.locked = value; }
                        });
                    }
                },
            );
            shared.subscriptions.0.lock().unwrap_or_else(|p| p.into_inner()).push((connection, id));
        });
    };
    subscribe(BusType::System, "org.freedesktop.login1", "org.freedesktop.login1.Manager", "PrepareForSleep");
    for name in ["org.freedesktop.ScreenSaver", "org.gnome.ScreenSaver", "org.mate.ScreenSaver", "org.cinnamon.ScreenSaver"] {
        subscribe(BusType::Session, name, name, "ActiveChanged");
    }
}
