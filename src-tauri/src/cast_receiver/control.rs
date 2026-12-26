use super::{relay::{self, Relay}, soap::{Action, Call, Fault, Reply}, transport::{self, Media, Player}, Network};
use crate::protocol::{PlaybackCommandDto as Command, PlaybackSnapshotDto};
use crate::AppState;
use futures_util::future::BoxFuture;
use std::net::Ipv4Addr;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager};

pub(super) type Handler = Arc<dyn Fn(Network, Ipv4Addr, Call) -> BoxFuture<'static, Reply> + Send + Sync>;

struct Core<'a>(&'a AppHandle, &'a AppState);

impl Player for Core<'_> {
    fn snapshot(&self) -> PlaybackSnapshotDto { self.1.playback_state.current() }

    fn busy(&self) -> bool {
        let snapshot = self.snapshot();
        snapshot.source_loading || self.1.casting_service.current_snapshot().session_id.is_some()
            || self.1.mpv_player.lock().map(|player| {
                player.get_property_string("idle-active").as_deref() != Ok("yes")
            }).unwrap_or(true)
    }

    fn load(&self, key: &str, media: &Media) -> Result<Relay, Fault> {
        let relay = Relay::start(media.url.clone(), media.hls())?;
        crate::commands::playback::load_receiver(self.0, self.1, key, &media.title, &relay.url, relay.live.clone())
            .map_err(|_| 501u16)?;
        Ok(relay)
    }

    fn command(&self, command: Command) -> Result<(), Fault> {
        let stop = matches!(command, Command::Stop);
        self.1.playback_service.execute_local_queued(command).map_err(|_| 501u16)?;
        if stop {
            let (_, cancelled) = self.1.playback_load_coordinator.cancel();
            let snapshot = self.1.playback_state.update(|s| {
                s.is_playing = false;
                s.is_buffering = false;
                s.playback_key = None;
                s.playback_session_id = None;
                s.title = None;
                s.position = 0.0;
                s.duration = 0.0;
                s.tracks.clear();
            });
            *self.1.current_playback_key.lock().unwrap_or_else(|p| p.into_inner()) = None;
            let _ = self.0.emit("playback-snapshot", snapshot);
            crate::commands::playback::publish_source_load_cancelled(self.0, cancelled);
        }
        Ok(())
    }
}

pub(super) fn handler(app: AppHandle) -> Handler {
    Arc::new(move |network, peer, call| {
        let app = app.clone();
        Box::pin(async move {
            let media = if call.action() == Action::SetAVTransportURI {
                let media = Media::parse(&call)?;
                relay::validate(&media.url).await?;
                Some(media)
            } else { None };
            let app_state = app.state::<AppState>();
            let _admission = app_state.playback_command_lock.lock().await;
            let mut receiver = app_state.cast_receiver.state();
            if receiver.blocked().is_some() || !receiver.servers.iter().any(|s| s.network == network) {
                return Err(701);
            }
            transport::execute(&mut receiver.session, &Core(&app, &app_state), network, peer, call, media)
        })
    })
}

pub(super) async fn stop_retired(app: &AppHandle, key: &str) {
    let state = app.state::<AppState>();
    let _admission = state.playback_command_lock.lock().await;
    let player = Core(app, &state);
    let snapshot = player.snapshot();
    if snapshot.playback_key.as_deref() == Some(key) && !snapshot.source_loading {
        let _ = player.command(Command::Stop);
    }
}

// mpv's event thread must never wait for playback admission or the command worker.
pub(crate) fn ready(app: AppHandle, key: String, seekable: bool) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let _admission = state.playback_command_lock.lock().await;
        let mut receiver = state.cast_receiver.state();
        let player = Core(&app, &state);
        if let Some(session) = receiver.session.as_mut().filter(|s| s.key == key) {
            if player.snapshot().playback_key.as_deref() == Some(&key) {
                session.ready(&player, seekable);
            }
        }
    });
}

pub(crate) fn ended(app: AppHandle, key: String, reason: i32, duration: f64) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let _admission = state.playback_command_lock.lock().await;
        let mut receiver = state.cast_receiver.state();
        if let Some(session) = receiver.session.as_mut().filter(|s| s.key == key && s.active()) {
            session.finish(reason, duration);
        }
    });
}
