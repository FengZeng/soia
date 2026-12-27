mod disc_image;
mod event_loop;
mod external_tracks;
mod ffi;
mod handle;
mod hdr_output;
mod logging;
mod series_match;
mod stream_https;
mod telemetry;
mod ytdlp;

pub(crate) use disc_image::{disc_image_protocol, probe_remote_disc_image, DiscImageProbe};
pub(crate) use event_loop::notify_deferred_seek;
#[cfg(target_os = "macos")]
pub(crate) use ffi::SoiaUtils;
pub(crate) use handle::MpvHandle;
pub(crate) use stream_https::is_https_callback_token;
pub(crate) use ytdlp::adapt as adapt_resolved_media;

use crate::media_gateway::HttpSourceOptions;

pub(crate) const USE_WEBDAV_STREAM_PROXY: bool = true;

pub(crate) fn rewrite_webdav_stream_url(url: &str, options: HttpSourceOptions) -> Option<String> {
    if !USE_WEBDAV_STREAM_PROXY && options.tls_certificate.is_none() && url.starts_with("https://") {
        return stream_https::rewrite_https_callback_url_with_options(url, options);
    }
    crate::media_gateway::create_loopback_http_media_url_with_options(url, options)
}

pub(crate) fn rewrite_network_stream_url(protocol: &str, url: &str) -> Option<String> {
    let protocol = protocol.trim().to_ascii_lowercase();
    match protocol.as_str() {
        "webdav" => rewrite_webdav_stream_url(url, HttpSourceOptions::default()),
        "smb" | "samba" => crate::media_gateway::create_loopback_smb_media_url(url),
        _ => crate::media_gateway::create_loopback_http_media_url(url)
            .or_else(|| crate::media_gateway::create_loopback_https_media_url(url))
            .or_else(|| crate::media_gateway::create_loopback_smb_media_url(url))
            .or_else(|| rewrite_https_callback_url(url)),
    }
}

pub(crate) fn rewrite_https_callback_url(url: &str) -> Option<String> {
    stream_https::rewrite_https_callback_url(url)
}

#[cfg(target_os = "android")]
pub(crate) fn register_android_context(
    env: &jni::JNIEnv<'_>,
    context: jni::objects::JObject<'_>,
) -> Result<(), String> {
    // FFmpeg borrows the reference for content:// access across Activity recreations.
    static APP_CONTEXT: std::sync::OnceLock<jni::objects::GlobalRef> = std::sync::OnceLock::new();
    let vm = env.get_java_vm().map_err(|e| e.to_string())?;
    let ret = unsafe {
        ffi::av_jni_set_java_vm(vm.get_java_vm_pointer().cast(), std::ptr::null_mut())
    };
    if ret < 0 {
        return Err(format!("av_jni_set_java_vm failed ({ret})"));
    }

    let global = env.new_global_ref(context).map_err(|e| e.to_string())?;
    if global.is_null() {
        return Err("Failed to retain the Android application context".into());
    }
    let app = APP_CONTEXT.get_or_init(|| global);
    let ret = unsafe { ffi::av_jni_set_android_app_ctx(app.as_raw().cast(), std::ptr::null_mut()) };
    if ret < 0 {
        return Err(format!("av_jni_set_android_app_ctx failed ({ret})"));
    }
    Ok(())
}

#[cfg(test)]
mod receiver_test;
#[cfg(test)]
pub(crate) use receiver_test::check_audio_video;
