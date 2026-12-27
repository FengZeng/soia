//! Remote playback is opt-in. Download jobs and the local CLI keep their own settings.
pub(crate) mod client;
pub(crate) mod discovery;
mod selection;
mod track;
mod cache;
mod credentials;
#[cfg(target_os = "android")]
mod android;

use crate::store::{json_io, storage_paths};
use serde::{Deserialize, Serialize};
use tauri::AppHandle;
use std::path::{Path, PathBuf};

pub(super) use selection::{resolve_media, resolve_cast};
pub(crate) use selection::Retry;
pub(crate) use track::{Attempt, Track};
pub(crate) use client::public_page;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode { Off, Local, Remote, Auto }

impl Default for Mode {
    fn default() -> Self {
        if cfg!(mobile) { Self::Off } else { Self::Local }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Server {
    instance_id: String,
    name: String,
    address: String,
    auth: String,
    route: String,
    #[serde(default)]
    discovered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential_id: Option<String>,
}

#[derive(Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preferences {
    mode: Mode,
    selected: Option<String>,
    servers: Vec<Server>,
}

fn path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(storage_paths::app_data_dir(app)?.join("yt_resolver.json"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Settings {
    #[serde(flatten)]
    prefs: Preferences,
    local_paths: Vec<String>,
}

#[tauri::command]
pub(crate) async fn resolver_settings(app: AppHandle) -> Result<Settings, String> {
    let prefs = {
        let _guard = WRITE.lock().await;
        read(&app)?
    };
    let local_paths = tauri::async_runtime::spawn_blocking(super::executable::discover)
        .await.map_err(|_| "resolver:settings".to_string())?;
    Ok(Settings { prefs, local_paths })
}

fn read(app: &AppHandle) -> Result<Preferences, String> {
    json_io::read_json_or_default(&path(app)?).map_err(|_| "resolver:settings".to_owned())
}

impl Preferences {
    fn active(self, has_binary: bool) -> Result<Option<Server>, String> {
        match self.mode {
            Mode::Off => Err("resolver:disabled".into()),
            Mode::Local if cfg!(mobile) => Err("resolver:disabled".into()),
            Mode::Local => Ok(None),
            Mode::Auto if has_binary && cfg!(desktop) => Ok(None),
            Mode::Remote | Mode::Auto => self.servers.into_iter()
                .find(|s| Some(&s.instance_id) == self.selected.as_ref())
                .map(Some).ok_or_else(|| "resolver:no_server".to_string()),
        }
    }
}

pub(super) fn active(app: &AppHandle, has_binary: bool) -> Result<Option<Server>, String> {
    read(app)?.active(has_binary)
}

static WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tauri::command]
pub(crate) async fn set_resolver_mode(app: AppHandle, mode: Mode) -> Result<Preferences, String> {
    if cfg!(mobile) && matches!(mode, Mode::Auto | Mode::Local) {
        return Err("resolver:disabled".into());
    }
    let _guard = WRITE.lock().await;
    let mut prefs = read(&app)?;
    if matches!(mode, Mode::Remote | Mode::Auto) && prefs.selected.is_none() {
        return Err("resolver:no_server".into());
    }
    prefs.mode = mode;
    json_io::write_json(&path(&app)?, &prefs).map_err(|_| "resolver:settings".to_string())?;
    cache::clear();
    Ok(prefs)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Target {
    address: String,
    instance_id: Option<String>,
    auth: Option<String>,
    #[serde(default)]
    discovered: bool,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(crate) enum Selection {
    Selected { prefs: Preferences, #[serde(rename = "oldTokenRetained")] old_token_retained: bool },
    TokenRequired { server: Server },
    ConfirmChange { server: Server },
}

#[tauri::command]
pub(crate) async fn select_resolver(
    app: AppHandle, target: Target, token: Option<String>, replace: bool,
) -> Result<Selection, String> {
    let _guard = WRITE.lock().await;
    select(&path(&app)?, target, token, replace).await
}

// Only a user selection reaches here. Discovery alone never sends credentials or changes playback.
async fn select(
    path: &Path, target: Target, token: Option<String>, replace: bool,
) -> Result<Selection, String> {
    let prefs: Preferences = json_io::read_json_or_default(path).map_err(|_| "resolver:settings")?;
    let (api, info) = client::Api::connect(&target.address).await?;
    let identified = target.instance_id.as_ref() == Some(&info.instance_id)
        && target.auth.as_ref() == Some(&info.auth);
    if !identified && (target.instance_id.is_some() || target.auth.is_some() || target.discovered
        || token.is_some() || replace) {
        return Err("resolver:identity".into());
    }
    let prior = prefs.servers.iter().find(|s| s.instance_id == info.instance_id);
    let same = prior.filter(|s| s.address == api.base && s.auth == info.auth);
    let server = Server {
        route: info.default_route()?,
        instance_id: info.instance_id,
        auth: info.auth,
        address: api.base.clone(),
        name: prior.map(|s| s.name.clone()).unwrap_or_else(|| api.base.clone()),
        discovered: same.map_or(target.discovered, |s| s.discovered),
        credential_id: same.and_then(|s| s.credential_id.clone()),
    };
    if prior.is_some() && same.is_none() && !replace {
        return Ok(Selection::ConfirmChange { server });
    }
    let provided = token.filter(|t| server.auth == "token" && !t.is_empty());
    if server.auth == "token" {
        let secret = match &provided {
            Some(value) => value.clone(),
            None if same.is_some() => match credentials::load(&server).await {
                Ok(secret) => secret,
                Err(e) if e == "resolver:unauthorized" => return Ok(Selection::TokenRequired { server }),
                Err(e) => return Err(e),
            },
            None => return Ok(Selection::TokenRequired { server }),
        };
        if let Err(e) = api.status(&secret).await {
            if e == "resolver:unauthorized" { return Ok(Selection::TokenRequired { server }); }
            return Err(e);
        }
    }
    commit_selection(path, prefs, server, provided, &mut credentials::System).await
}

async fn commit_selection(
    path: &Path, mut prefs: Preferences, mut server: Server, secret: Option<String>,
    tokens: &mut impl credentials::TokenStore,
) -> Result<Selection, String> {
    // Never overwrite the live key, even when rotating a token at the same endpoint.
    let staged = secret.is_some();
    if let Some(secret) = secret {
        server.credential_id = Some(uuid::Uuid::new_v4().to_string());
        tokens.store(&server, secret).await?;
    }
    let old = prefs.servers.iter().find(|s| s.instance_id == server.instance_id && s.auth == "token"
        && (server.auth != "token" || s.address != server.address || s.credential_id != server.credential_id)).cloned();
    prefs.mode = Mode::Remote;
    prefs.selected = Some(server.instance_id.clone());
    prefs.servers.retain(|s| s.instance_id != server.instance_id);
    prefs.servers.push(server.clone());
    if json_io::write_json(path, &prefs).is_err() {
        // Directory sync can fail after rename. Never roll back a key the file already references.
        if json_io::read_json_or_default::<Preferences>(path).as_ref() != Ok(&prefs) {
            if staged && tokens.remove(&server).await.is_err() {
                return Err("resolver:rollback".into());
            }
            return Err("resolver:settings".into());
        }
    }
    cache::clear();
    // The new selection is already committed even if the old keyring entry cannot be removed.
    let old_token_retained = match old {
        Some(old) => tokens.remove(&old).await.is_err(),
        None => false,
    };
    Ok(Selection::Selected { prefs, old_token_retained })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResetResult {
    prefs: Preferences,
    pub(crate) cleanup_incomplete: bool,
}

#[tauri::command]
pub(crate) async fn reset_resolvers(app: AppHandle) -> Result<ResetResult, String> {
    let _guard = WRITE.lock().await;
    reset(&path(&app)?, &mut credentials::System).await
}

async fn reset(path: &Path, tokens: &mut impl credentials::TokenStore) -> Result<ResetResult, String> {
    let previous = json_io::read_json_or_default::<Preferences>(path);
    // A missing file selects the platform defaults. Detach it before deleting any live keys.
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("resolver:settings".into()),
    }
    cache::clear();
    let mut cleanup_incomplete = previous.is_err();
    if let Ok(previous) = previous {
        for server in previous.servers.iter().filter(|s| s.auth == "token") {
            if tokens.remove(server).await.is_err() { cleanup_incomplete = true; }
        }
    }
    Ok(ResetResult { prefs: Preferences::default(), cleanup_incomplete })
}

pub(super) async fn playlist(server: Server, url: &str) -> Result<super::ResolvedPlaylist, String> {
    client::playlist(server, url).await
}

#[cfg(test)]
mod tests;
