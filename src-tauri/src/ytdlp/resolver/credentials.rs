//! A token belongs to one confirmed instance AND endpoint (including TLS and base path).
use super::Server;

pub(super) fn account(server: &Server) -> String {
    let base = format!("{}@{}", server.instance_id, server.address);
    // Existing installations use the unversioned account until the user replaces its token.
    match &server.credential_id {
        Some(id) => format!("{base}#{id}"),
        None => base,
    }
}

pub(super) trait TokenStore {
    async fn store(&mut self, server: &Server, secret: String) -> Result<(), String>;
    async fn remove(&mut self, server: &Server) -> Result<(), String>;
}

pub(super) struct System;

impl TokenStore for System {
    async fn store(&mut self, server: &Server, secret: String) -> Result<(), String> {
        store(server, secret).await
    }

    async fn remove(&mut self, server: &Server) -> Result<(), String> {
        remove(server).await
    }
}

#[cfg(not(target_os = "android"))]
async fn access(server: &Server, op: impl FnOnce(keyring::Entry) -> keyring::Result<String> + Send + 'static)
    -> Result<String, String>
{
    let key = account(server);
    tauri::async_runtime::spawn_blocking(move || {
        let entry = keyring::Entry::new("Soia.YtResolver", &key)
            .map_err(|_| "resolver:keyring".to_string())?;
        op(entry).map_err(|e| match e {
            keyring::Error::NoEntry => "resolver:unauthorized".to_string(),
            _ => "resolver:keyring".to_string(),
        })
    }).await.map_err(|_| "resolver:keyring".to_string())?
}

#[cfg(not(target_os = "android"))]
pub(super) async fn load(server: &Server) -> Result<String, String> {
    access(server, |entry| entry.get_password()).await
}

#[cfg(not(target_os = "android"))]
pub(super) async fn store(server: &Server, token: String) -> Result<(), String> {
    access(server, move |entry| entry.set_password(&token).map(|_| String::new())).await.map(drop)
}

#[cfg(not(target_os = "android"))]
pub(super) async fn remove(server: &Server) -> Result<(), String> {
    access(server, |entry| match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(String::new()),
        Err(error) => Err(error),
    }).await.map(drop)
}

#[cfg(target_os = "android")]
pub(super) async fn load(server: &Server) -> Result<String, String> {
    super::android::token("load", account(server), String::new()).await?
        .ok_or_else(|| "resolver:unauthorized".into())
}

#[cfg(target_os = "android")]
pub(super) async fn store(server: &Server, token: String) -> Result<(), String> {
    super::android::token("store", account(server), token).await.map(drop)
}

#[cfg(target_os = "android")]
pub(super) async fn remove(server: &Server) -> Result<(), String> {
    super::android::token("remove", account(server), String::new()).await.map(drop)
}
