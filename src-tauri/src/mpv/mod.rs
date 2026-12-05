mod disc_image;
mod event_loop;
mod external_tracks;
mod ffi;
mod handle;
mod hdr_output;
mod series_match;
mod stream_https;
mod ytdlp;

pub(crate) use disc_image::{disc_image_protocol, remote_disc_image_protocol};
#[cfg(target_os = "macos")]
pub(crate) use ffi::SoiaUtils;
pub(crate) use handle::MpvHandle;
pub(crate) use ytdlp::{try_resolve as try_resolve_with_ytdlp, ResolvedMpvMedia};

pub(crate) const USE_SMB_STREAM_PROXY: bool = true;
pub(crate) const USE_WEBDAV_STREAM_PROXY: bool = true;

pub(crate) fn register_stream_basic_auth(playback_url: &str, username: &str, password: &str) {
    crate::media_gateway::register_basic_auth(playback_url, username, password);
    stream_https::register_basic_auth(playback_url, username, password);
}

pub(crate) fn prepare_network_stream_url(
    protocol: &str,
    url: &str,
    username: &str,
    password: &str,
    tls_certificate_der: Option<&str>,
) -> Result<String, String> {
    crate::media_gateway::register_tls_certificate(url, tls_certificate_der);
    let username = username.trim();
    if username.is_empty() {
        return Ok(url.to_string());
    }

    register_stream_basic_auth(url, username, password);
    let protocol = protocol.trim().to_ascii_lowercase();
    if matches!(protocol.as_str(), "smb" | "samba") && !USE_SMB_STREAM_PROXY {
        return crate::network::protocols::smb::playback_url_with_credentials(
            url,
            username,
            password,
        );
    }

    Ok(url.to_string())
}

pub(crate) fn rewrite_network_stream_url(protocol: &str, url: &str) -> Option<String> {
    let protocol = protocol.trim().to_ascii_lowercase();
    match protocol.as_str() {
        "webdav" => {
            if USE_WEBDAV_STREAM_PROXY {
                crate::media_gateway::create_loopback_http_media_url(url)
                    .or_else(|| crate::media_gateway::create_loopback_https_media_url(url))
            } else {
                rewrite_https_callback_url(url)
                    .or_else(|| crate::media_gateway::create_loopback_http_media_url(url))
            }
        }
        "smb" | "samba" => {
            if USE_SMB_STREAM_PROXY {
                crate::media_gateway::create_loopback_smb_media_url(url)
            } else {
                None
            }
        }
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
