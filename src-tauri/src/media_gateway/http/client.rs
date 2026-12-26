use reqwest::blocking::Client as BlockingClient;
use reqwest::Client;
use crate::ytdlp::resolver::client::PublicMediaDns;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::AppHandle;

pub(crate) const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);

static MEDIA_GATEWAY_PINNED_CLIENT: Mutex<Option<(String, Client)>> = Mutex::new(None);
static MEDIA_GATEWAY_CLIENT: OnceLock<Mutex<Option<CachedClient>>> = OnceLock::new();

struct CachedClient {
    proxy_key: Option<String>,
    public_only: bool,
    client: Client,
}

pub(in crate::media_gateway) fn build_blocking_client(
    app_handle: &AppHandle, public_only: bool,
) -> Result<BlockingClient, String> {
    let proxy_key = crate::network::proxy::current_proxy_key(app_handle)?;
    let builder = BlockingClient::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(UPSTREAM_READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate();
    let builder = if let Some(proxy_url) = proxy_key.as_deref() {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|error| error.to_string())?;
        builder.proxy(proxy)
    } else if public_only {
        builder.no_proxy().dns_resolver(Arc::new(PublicMediaDns))
    } else {
        builder
    };
    builder.build().map_err(|error| error.without_url().to_string())
}

pub(in crate::media_gateway) fn build_client(
    app_handle: Option<&AppHandle>,
    certificate: Option<&str>,
    public_only: bool,
) -> Result<Client, String> {
    let builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(UPSTREAM_READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate();
    if let Some(certificate) = certificate {
        let mut cached = MEDIA_GATEWAY_PINNED_CLIENT
            .lock()
            .map_err(|error| error.to_string())?;
        if let Some((_, client)) = cached.as_ref().filter(|(pin, _)| pin == certificate) {
            return Ok(client.clone());
        }
        let client = crate::network::tls::configure_pinned_client_builder(builder, Some(certificate))?
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.without_url().to_string())?;
        *cached = Some((certificate.to_owned(), client.clone()));
        return Ok(client);
    }
    let proxy_key = app_handle
        .map(crate::network::proxy::current_proxy_key)
        .transpose()?
        .flatten();
    let client_cache = MEDIA_GATEWAY_CLIENT.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = client_cache.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.proxy_key == proxy_key && cached.public_only == public_only {
                return Ok(cached.client.clone());
            }
        }
    }

    let builder = if public_only && proxy_key.is_none() {
        builder.no_proxy().dns_resolver(Arc::new(PublicMediaDns))
    } else { builder };
    let client = configure_client_builder_with_proxy_key(builder, proxy_key.as_deref())?
        .build()
        .map_err(|error| error.without_url().to_string())?;

    if let Ok(mut guard) = client_cache.lock() {
        *guard = Some(CachedClient {
            proxy_key,
            public_only,
            client: client.clone(),
        });
    }
    Ok(client)
}

fn configure_client_builder_with_proxy_key(
    builder: reqwest::ClientBuilder,
    proxy_key: Option<&str>,
) -> Result<reqwest::ClientBuilder, String> {
    let Some(proxy_url) = proxy_key else {
        return Ok(builder);
    };
    let proxy = reqwest::Proxy::all(proxy_url).map_err(|error| error.to_string())?;
    Ok(builder.proxy(proxy))
}
