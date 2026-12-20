mod disc_image;
mod event_loop;
mod external_tracks;
mod ffi;
mod handle;
mod hdr_output;
mod logging;
mod series_match;
mod stream_https;
mod ytdlp;

pub(crate) use disc_image::{disc_image_protocol, probe_remote_disc_image, DiscImageProbe};
#[cfg(target_os = "macos")]
pub(crate) use ffi::SoiaUtils;
pub(crate) use handle::MpvHandle;
pub(crate) use stream_https::is_https_callback_token;
pub(crate) use ytdlp::{try_resolve as try_resolve_with_ytdlp, ResolvedMpvMedia};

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
pub(crate) fn register_java_vm(vm: *mut std::ffi::c_void) -> Result<(), String> {
    let ret = unsafe { ffi::av_jni_set_java_vm(vm, std::ptr::null_mut()) };
    if ret < 0 {
        Err(format!("av_jni_set_java_vm failed with error code: {ret}"))
    } else {
        Ok(())
    }
}
