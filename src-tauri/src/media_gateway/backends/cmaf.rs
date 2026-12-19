use super::{HlsCmafSession, LocalFileMediaSourceBackend, MediaSourceBackend};
use crate::media_gateway::cast::{cast_media_leases, CastMediaEndpoint};
use crate::media_gateway::lease::ResourceRegistration;
use crate::media_gateway::registry::{register_cast_media_source, remove_media_sources};
use crate::media_gateway::wire::write_response;
use crate::media_gateway::DownloadSpeedMeterHandle;
use futures_util::future::BoxFuture;
use std::sync::Arc;
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

/// Serves one locally generated CMAF playlist. Each completed init/segment file is registered as
/// a separate lease-protected resource before it is mentioned to the receiver.
pub(in crate::media_gateway) struct HlsCmafMediaSourceBackend {
    session: Arc<HlsCmafSession>,
    endpoint: CastMediaEndpoint,
    origin_label: String,
}

impl HlsCmafMediaSourceBackend {
    pub(in crate::media_gateway) fn new(
        session: Arc<HlsCmafSession>,
        endpoint: CastMediaEndpoint,
    ) -> Self {
        let origin_label = format!("cmaf:{}", session.origin());
        Self {
            session,
            endpoint,
            origin_label,
        }
    }

    async fn handle_playlist(&self, stream: &mut TcpStream, method: &str) -> Result<(), String> {
        self.session.wait_until_ready().await?;
        let playlist = self.session.playlist()?;
        let body = self.rewrite_playlist(&playlist)?.into_bytes();
        write_response(
            stream,
            200,
            "OK",
            "application/vnd.apple.mpegurl",
            Some(body.len() as u64),
            None,
            None,
        )
        .await?;
        if method != "HEAD" {
            stream.write_all(&body).await.map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn rewrite_playlist(&self, playlist: &str) -> Result<String, String> {
        playlist
            .lines()
            .map(|line| self.rewrite_playlist_line(line))
            .collect::<Result<Vec<_>, _>>()
            .map(|lines| lines.join("\n"))
    }

    fn rewrite_playlist_line(&self, line: &str) -> Result<String, String> {
        if line.trim().is_empty() {
            return Ok(line.to_string());
        }
        if !line.starts_with('#') {
            return self.resource_url(line.trim());
        }
        let mut rewritten = String::with_capacity(line.len());
        let mut rest = line;
        while let Some(index) = rest.find("URI=\"") {
            let (before, after_prefix) = rest.split_at(index);
            rewritten.push_str(before);
            rewritten.push_str("URI=\"");
            let uri_start = &after_prefix[5..];
            let Some(end) = uri_start.find('\"') else {
                return Err("invalid CMAF playlist URI attribute".to_string());
            };
            rewritten.push_str(&self.resource_url(&uri_start[..end])?);
            rest = &uri_start[end..];
        }
        rewritten.push_str(rest);
        Ok(rewritten)
    }

    fn resource_url(&self, name: &str) -> Result<String, String> {
        let path = self
            .session
            .resource_path(name)
            .ok_or_else(|| format!("CMAF resource is not ready: {name}"))?;
        let origin = format!("{}:{name}", self.origin_label);
        if let Some(source_id) = cast_media_leases()
            .lock()
            .ok()
            .and_then(|leases| leases.resource_source(&self.endpoint.lease_token, &origin))
        {
            return Ok(format!(
                "{}/cast/{}/resource/{source_id}",
                self.endpoint.public_base_url, self.endpoint.lease_token,
            ));
        }
        let backend = Arc::new(LocalFileMediaSourceBackend::new(&path)?);
        let source_id = register_cast_media_source(backend)
            .ok_or_else(|| "failed to register CMAF cast resource".to_string())?;
        let registration = cast_media_leases()
            .lock()
            .ok()
            .map(|mut leases| {
                leases.register_resource(&self.endpoint.lease_token, origin, source_id.clone())
            })
            .unwrap_or(ResourceRegistration::LeaseUnavailable);
        match registration {
            ResourceRegistration::Registered => {}
            ResourceRegistration::Existing(existing_source_id) => {
                remove_media_sources(vec![source_id]);
                return Ok(format!(
                    "{}/cast/{}/resource/{existing_source_id}",
                    self.endpoint.public_base_url, self.endpoint.lease_token,
                ));
            }
            ResourceRegistration::LeaseUnavailable => {
                remove_media_sources(vec![source_id]);
                return Err("CMAF cast lease is no longer available".to_string());
            }
            ResourceRegistration::AtCapacity => {
                remove_media_sources(vec![source_id]);
                return Err("CMAF cast resource limit reached".to_string());
            }
        }
        Ok(format!(
            "{}/cast/{}/resource/{source_id}",
            self.endpoint.public_base_url, self.endpoint.lease_token,
        ))
    }
}

impl MediaSourceBackend for HlsCmafMediaSourceBackend {
    fn label(&self) -> &'static str {
        "hls-cmaf"
    }

    fn origin(&self) -> &str {
        &self.origin_label
    }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle {
        self.session.download_speed_meter()
    }

    fn shutdown(&self) {
        self.session.cancel();
    }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a AppHandle>,
        stream: &'a mut TcpStream,
        method: &'a str,
        _range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { self.handle_playlist(stream, method).await })
    }
}
