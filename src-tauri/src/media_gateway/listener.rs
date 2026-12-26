//! Each listener keeps its own runtime. Only a cast starts the LAN listener.
use super::cast::cleanup_expired_cast_media_leases;
use super::range::initialize_parallel_range_setting;
use super::router::{handle_connection, handle_lan_connection};
use log::{debug, info, warn};
use std::net::TcpListener as StdTcpListener;
use std::sync::OnceLock;
use std::time::Duration;
use tauri::AppHandle;
use tokio::net::TcpListener;

const CAST_MEDIA_LEASE_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

pub(super) static LOOPBACK_MEDIA_BASE_URL: OnceLock<String> = OnceLock::new();

static LAN_MEDIA_PORT: OnceLock<u16> = OnceLock::new();

pub(crate) fn start_loopback_listener(app_handle: AppHandle) -> Result<(), String> {
    initialize_parallel_range_setting(&app_handle);

    if LOOPBACK_MEDIA_BASE_URL.get().is_some() {
        return Ok(());
    }

    let listener = StdTcpListener::bind(("127.0.0.1", 0)).map_err(|error| error.to_string())?;
    let addr = listener.local_addr().map_err(|error| error.to_string())?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;

    // Do not publish a gateway URL until its worker can accept connections.
    let (ready, started) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("soia-media-gateway".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_io()
                .enable_time()
                .thread_name("soia-media-gateway-worker")
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    warn!("failed to create async runtime: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                match TcpListener::from_std(listener) {
                    Ok(listener) => {
                        if ready.send(()).is_ok() {
                            serve_loopback(listener, app_handle).await;
                        }
                    }
                    Err(error) => warn!("failed to adopt listener: {error}"),
                }
            });
        })
        .map_err(|error| error.to_string())?;

    started.recv().map_err(|_| "media gateway worker failed to start".to_string())?;
    let _ = LOOPBACK_MEDIA_BASE_URL.set(format!("http://{addr}"));
    info!("loopback listener on http://{addr}");
    Ok(())
}

pub(super) fn start_lan_listener(app_handle: AppHandle) -> Result<u16, String> {
    if let Some(port) = LAN_MEDIA_PORT.get() {
        return Ok(*port);
    }

    let listener = StdTcpListener::bind(("0.0.0.0", 0)).map_err(|error| error.to_string())?;
    let addr = listener.local_addr().map_err(|error| error.to_string())?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let port = addr.port();
    std::thread::Builder::new()
        .name("soia-cast-media-gateway".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_io()
                .enable_time()
                .thread_name("soia-cast-media-gateway-worker")
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    warn!("failed to create LAN runtime: {error}");
                    return;
                }
            };
            runtime.block_on(async move {
                match TcpListener::from_std(listener) {
                    Ok(listener) => {
                        tokio::spawn(async {
                            loop {
                                tokio::time::sleep(CAST_MEDIA_LEASE_CLEANUP_INTERVAL).await;
                                cleanup_expired_cast_media_leases();
                            }
                        });
                        serve_lan(listener, app_handle).await;
                    }
                    Err(error) => warn!("failed to adopt LAN listener: {error}"),
                }
            });
        })
        .map_err(|error| error.to_string())?;
    let _ = LAN_MEDIA_PORT.set(port);
    info!("LAN listener bound on port {port}");
    Ok(port)
}

fn is_client_disconnect_error(error: &str) -> bool {
    error.contains("Broken pipe")
        || error.contains("Connection reset by peer")
        || error.contains("connection reset by peer")
}

async fn serve_loopback(listener: TcpListener, app_handle: AppHandle) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let app_handle = app_handle.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, &app_handle).await {
                        if is_client_disconnect_error(&error) {
                            debug!("client disconnected: {error}");
                        } else {
                            warn!("request failed: {error}");
                        }
                    }
                });
            }
            Err(error) => warn!("accept failed: {error}"),
        }
    }
}

async fn serve_lan(listener: TcpListener, app_handle: AppHandle) {
    loop {
        match listener.accept().await {
            Ok((stream, peer_addr)) => {
                let app_handle = app_handle.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_lan_connection(stream, peer_addr.ip(), &app_handle).await {
                        if is_client_disconnect_error(&error) {
                            debug!("LAN client disconnected: {error}");
                        } else {
                            warn!("LAN request failed: {error}");
                        }
                    }
                });
            }
            Err(error) => warn!("LAN accept failed: {error}"),
        }
    }
}
