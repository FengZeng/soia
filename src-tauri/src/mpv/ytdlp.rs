use crate::ytdlp::ResolvedMedia;

const GATEWAY_UNAVAILABLE: &str = "Could not open YtResolver media through the Soia media gateway.";

pub(crate) struct ResolvedMpvMedia {
    pub(crate) retry: Option<crate::ytdlp::resolver::Retry>,
    pub(crate) url: String,
    pub(crate) title: Option<String>,
    pub(crate) is_live_playback: bool,
}

/// Remote media must stay behind the gateway for redirect checks, headers and denial tracking.
pub(crate) fn adapt(resolved: ResolvedMedia) -> Result<ResolvedMpvMedia, String> {
    let urls = match &resolved.retry {
        Some(ticket) => crate::media_gateway::create_loopback_media_urls(
            &resolved.streams, Some(ticket.denied.clone()),
        ).ok_or(GATEWAY_UNAVAILABLE)?,
        None => resolved.streams.iter().map(|stream| {
            crate::media_gateway::create_loopback_media_urls(std::slice::from_ref(stream), None)
                .and_then(|mut urls| urls.pop())
                .unwrap_or_else(|| stream.url.clone())
        }).collect(),
    };
    let url = match urls.as_slice() {
        [] => return Err(GATEWAY_UNAVAILABLE.into()),
        [url] => url.clone(),
        _ => build_edl_url(&urls),
    };
    Ok(ResolvedMpvMedia {
        retry: resolved.retry,
        url,
        title: resolved.title,
        is_live_playback: resolved.is_live_playback,
    })
}

fn build_edl_url(urls: &[String]) -> String {
    let mut edl = String::from("edl://");
    for url in urls {
        edl.push_str(&format!(
            "!new_stream;!no_clip;!no_chapters;%{}%{};",
            url.len(),
            url
        ));
    }
    edl.trim_end_matches(';').to_string()
}
