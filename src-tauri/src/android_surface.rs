//! The mediacodec_embed VO expects a Java Surface jobject as wid.
use crate::mpv::MpvHandle;
use jni::objects::{GlobalRef, JObject};
use jni::JNIEnv;
use log::{error, warn};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

struct SurfaceState {
    player: Weak<Mutex<MpvHandle>>,
    diagnostics: Weak<crate::diagnostics::PlaybackDiagnostics>,
    current: Option<GlobalRef>,
    // mpv borrows this jobject until we replace or clear wid.
    bound: Option<GlobalRef>,
    size: (u32, u32),
    video_layout: (i32, i32, i32),
    playing: bool,
}

static SURFACE: Mutex<SurfaceState> = Mutex::new(SurfaceState {
    player: Weak::new(),
    diagnostics: Weak::new(),
    current: None,
    bound: None,
    size: (0, 0),
    video_layout: (0, 0, 0),
    playing: false,
});

fn state() -> MutexGuard<'static, SurfaceState> {
    SURFACE.lock().unwrap_or_else(|err| err.into_inner())
}

pub(crate) fn set_player(player: &crate::AppState) {
    let mut surface = state();
    surface.player = Arc::downgrade(&player.mpv_player);
    surface.diagnostics = Arc::downgrade(&player.diagnostics);
    if surface.current.is_some() {
        player.diagnostics.surface("surface.available", surface.size.0, surface.size.1);
    }
}

fn record_surface(event: &'static str) {
    let surface = state();
    if let Some(diagnostics) = surface.diagnostics.upgrade() {
        diagnostics.surface(event, surface.size.0, surface.size.1);
    }
}

// Read the latest values on the UI thread. A queued update can outlive the
// Surface that triggered it, or arrive after a pause or a new file.
fn sync_video_state() {
    tauri::wry::prelude::dispatch(|env, activity, _| {
        let ((width, height, rotation), playing) = {
            let surface = state();
            (surface.video_layout, surface.playing && surface.current.is_some())
        };
        let args = [width.into(), height.into(), rotation.into(), playing.into()];
        if let Err(error) = env.call_method(activity, "setVideoState", "(IIIZ)V", &args) {
            let _ = env.exception_clear();
            warn!("Failed to update Android video state: {error}");
        }
    });
}

pub(crate) fn set_video_layout(layout: (i32, i32, i32)) {
    let mut surface = state();
    if surface.video_layout == layout {
        return;
    }
    surface.video_layout = layout;
    drop(surface);
    sync_video_state();
}

pub(crate) fn set_playing(playing: bool) {
    let mut surface = state();
    if surface.playing == playing {
        return;
    }
    surface.playing = playing;
    drop(surface);
    sync_video_state();
}

// Call with the player locked. Never hold the Surface mutex across an mpv
// call, since changing wid can synchronously rebuild the video output.
pub(crate) fn apply_current_surface_to_mpv(mpv: &MpvHandle) -> Result<(), String> {
    let surface = state().current.clone().ok_or("No Android video surface available")?;
    let wid = surface.as_raw();
    let result = mpv.set_option_int("wid", wid as i64);
    if result < 0 {
        return Err(format!("Failed to set Android video surface (mpv error {result})"));
    }
    state().bound = Some(surface);
    crate::mpv_set_option_string_checked(mpv, "hwdec", "mediacodec")?;
    crate::mpv_set_option_string_checked(mpv, "vo", "mediacodec_embed")?;
    if state().current.as_ref().map(|s| s.as_raw()) != Some(wid) {
        return Err("Android video surface changed during setup".to_string());
    }
    record_surface("surface.bound");
    Ok(())
}

#[no_mangle]
pub extern "system" fn Java_com_soia_player_MainActivity_nativeRegisterApplicationContext(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    context: JObject<'_>,
) {
    if let Err(error) = crate::mpv::register_android_context(&env, context) {
        if !env.exception_check().unwrap_or(true) {
            let _ = env.throw_new("java/lang/IllegalStateException", error);
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_soia_player_MainActivity_nativeOnSurfaceCreated(
    env: JNIEnv<'_>,
    _activity: JObject<'_>,
    surface: JObject<'_>,
) {
    let current = match env.new_global_ref(surface) {
        Ok(reference) if !reference.is_null() => reference,
        Ok(_) => {
            error!("Failed to retain Android video surface");
            return;
        }
        Err(error) => {
            error!("Failed to retain Android video surface: {error}");
            return;
        }
    };
    state().current = Some(current);
    record_surface("surface.created");
    sync_video_state();
}

#[no_mangle]
pub extern "system" fn Java_com_soia_player_MainActivity_nativeOnSurfaceChanged(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    width: i32,
    height: i32,
) {
    if width <= 0 || height <= 0 {
        return;
    }
    let player = {
        let mut surface = state();
        surface.size = (width as u32, height as u32);
        surface.player.upgrade()
    };
    let Some(player) = player else { return };
    record_surface("surface.resized");
    // The size callback also fires after creation. Rebind an existing player
    // on resume without waiting for another loadfile or blocking Android's UI.
    tauri::async_runtime::spawn_blocking(move || {
        let Ok(mut mpv) = player.lock() else { return };
        let ((width, height), rebind) = {
            let surface = state();
            let Some(current) = &surface.current else { return };
            let rebind = surface.bound.as_ref().map(|s| s.as_raw()) != Some(current.as_raw());
            (surface.size, rebind)
        };
        if rebind {
            if let Err(error) = apply_current_surface_to_mpv(&mpv) {
                record_surface("surface.failed");
                warn!("Failed to restore Android video surface: {error}");
            }
        }
        mpv.render_target_resize(width, height);
    });
}

#[no_mangle]
pub extern "system" fn Java_com_soia_player_MainActivity_nativeOnSurfaceDestroyed(
    env: JNIEnv<'_>,
    _activity: JObject<'_>,
    surface: JObject<'_>,
) {
    let matches = |s: &GlobalRef| env.is_same_object(s.as_obj(), &surface).unwrap_or(false);
    let player = {
        let mut state = state();
        if state.current.as_ref().is_some_and(matches) {
            state.current = None;
            state.size = (0, 0);
        }
        state.player.upgrade()
    };
    let Some(player) = player else { return };
    // Synchronize with any in-flight load/rebind before Kotlin releases the texture.
    // A late callback from another Activity must not detach its replacement.
    let mpv = player.lock().unwrap_or_else(|err| err.into_inner());
    if !state().bound.as_ref().is_some_and(matches) {
        return;
    }
    record_surface("surface.destroyed");
    // Changing vo synchronously tears down the decoder and its Surface. Never
    // set an invalid wid while mediacodec_embed is selected (it asserts on it).
    // Leave pause and the selected tracks alone across the transition.
    if let Err(error) = crate::mpv_set_option_string_checked(&mpv, "vo", "null") {
        warn!("Failed to detach Android video output: {error}");
        if mpv.command(&["stop"]) < 0 {
            error!("Failed to stop playback after losing the Android video surface");
        }
        return;
    }
    if mpv.set_option_int("wid", -1) < 0 {
        warn!("Failed to clear Android wid, retaining the reference until rebind");
        return;
    }
    state().bound = None;
    record_surface("surface.detached");
}

pub(crate) fn set_system_bar_theme(theme: &str) {
    let theme = theme.to_owned();
    tauri::wry::prelude::dispatch(move |env, activity, _| {
        let result = env.new_string(theme).and_then(|name| {
            env.call_method(activity, "setSystemBarTheme", "(Ljava/lang/String;)V", &[(&name).into()])
        });
        if let Err(error) = result {
            let _ = env.exception_clear();
            warn!("Failed to set Android system bar theme: {error}");
        }
    });
}

pub(crate) fn set_immersive_mode(enabled: bool) {
    tauri::wry::prelude::dispatch(move |env, activity, _| {
        if let Err(error) = env.call_method(activity, "setImmersiveMode", "(Z)V", &[enabled.into()]) {
            let _ = env.exception_clear();
            warn!("Failed to set Android immersive mode: {error}");
        }
    });
}
