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
        snapshot.source_loading
            || self.1.mpv_player.lock().map(|player| {
                player.get_property_string("idle-active").as_deref() != Ok("yes")
            }).unwrap_or(true)
    }

    fn load(&self, key: &str, media: &Media, speed: f64) -> Result<(Relay, u64), Fault> {
        let relay = Relay::start(media.url.clone(), media.hls())?;
        let options = crate::commands::playback::ReceiverLoadOptions { live: relay.live.clone(), speed };
        let generation = crate::commands::playback::load_receiver(self.0, self.1, key, &media.title, &relay.url, options)
            .map_err(|_| 501u16)?;
        Ok((relay, generation))
    }

    fn command(&self, command: Command) -> Result<(), Fault> {
        let stop = matches!(command, Command::Stop);
        self.1.playback_service.execute_local_queued(command).map_err(|_| 501u16)?;
        if stop { self.clear(); }
        Ok(())
    }
}

impl Core<'_> {
    fn clear(&self) {
        let (_, cancelled) = self.1.playback_load_coordinator.cancel();
        self.1.diagnostics.cancel_pending(cancelled.generation);
        clear_snapshot(self.0, self.1);
        crate::commands::playback::publish_source_load_cancelled(self.0, cancelled);
    }
}

fn clear_snapshot(app: &AppHandle, state: &AppState) {
    let snapshot = state.playback_state.update(|s| {
        s.is_playing = false;
        s.is_buffering = false;
        s.playback_key = None;
        s.receiver_navigation = None;
        s.playback_session_id = None;
        s.title = None;
        s.position = 0.0;
        s.duration = 0.0;
        s.buffered_position = 0.0;
        s.download_speed_bps = 0.0;
        s.tracks.clear();
    });
    *state.current_playback_key.lock().unwrap_or_else(|p| p.into_inner()) = None;
    let _ = app.emit("playback-snapshot", snapshot);
}

// Called under playback admission after reserving a new local generation.
// Do not cancel that generation while stopping its predecessor.
pub(crate) fn take_over(app: &AppHandle, state: &AppState) {
    let mut receiver = state.cast_receiver.state();
    receiver.retire_session();
    let retired = receiver.retired.take();
    drop(receiver);
    if retired.is_some() && state.playback_state.current().playback_key == retired {
        if state.playback_service.execute_local_queued(Command::Stop).is_err() {
            log::warn!("Failed to stop the previous DLNA receiver item");
        }
        clear_snapshot(app, state);
    }
}

// Local Stop has already cancelled Core's generation and issued the mpv command.
pub(crate) fn stopped_locally(app: &AppHandle, state: &AppState) {
    let mut receiver = state.cast_receiver.state();
    receiver.revision = receiver.revision.wrapping_add(1);
    let snapshot = state.playback_state.current();
    if let Some(session) = receiver.session.as_mut() {
        session.stop_locally(snapshot.duration);
    }
    if snapshot.playback_key.as_deref().is_some_and(super::is_receiver_key) {
        clear_snapshot(app, state);
    }
}

// Called under playback admission, before normal navigation reserves a new
// generation and takes playback away from the receiver.
pub(crate) fn navigate(app: &AppHandle, state: &AppState, next: bool, snapshot: &PlaybackSnapshotDto) -> bool {
    let mut receiver = state.cast_receiver.state();
    if !snapshot.playback_key.as_deref().is_some_and(super::is_receiver_key) {
        // Absorb repeated clicks during the gap between Stop and the new Play.
        return snapshot.playback_key.is_none() && receiver.session.as_ref().is_some_and(|s| !s.expired());
    }
    let Some(session) = receiver.session.as_mut() else { return true; };
    let generation = session.generation;
    if !next || state.playback_load_coordinator.current() != generation {
        return true;
    }
    let Some(receipt) = session.request_next(snapshot) else { return true; };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // Neither playback admission nor the session lock is held while the
        // controller polls. Stop, local opens and replacement URIs can win.
        receipt.wait().await;
        let state = app.state::<AppState>();
        let _admission = state.playback_command_lock.lock().await;
        let mut receiver = state.cast_receiver.state();
        if let Some(session) = receiver.session.as_mut().filter(|s| s.generation == generation) {
            if state.playback_load_coordinator.current() == generation {
                session.complete_next(&Core(&app, &state), &receipt);
            } else {
                session.cancel_next("superseded");
            }
        }
    });
    true
}

pub(super) fn handler(app: AppHandle) -> Handler {
    Arc::new(move |network, peer, call| {
        let app = app.clone();
        Box::pin(async move {
            let state = app.state::<AppState>();
            let setting = call.action() == Action::SetAVTransportURI;
            let media = setting.then(|| Media::parse(&call)).transpose()?;
            // Never hold either lock during DNS. A later URI, local open, Stop
            // or a disabled listener invalidates an outstanding validation.
            let revision = {
                let mut receiver = state.cast_receiver.state();
                if receiver.blocked().is_some() { return Err(701); }
                if setting {
                    if receiver.session.as_ref().is_some_and(|s| s.reserved() && !s.owned_by(network, peer)) {
                        return Err(701);
                    }
                    receiver.revision = receiver.revision.wrapping_add(1);
                }
                receiver.revision
            };
            if let Some(media) = &media { relay::validate(&media.url).await?; }
            let _admission = state.playback_command_lock.lock().await;
            let mut receiver = state.cast_receiver.state();
            if receiver.revision != revision || receiver.blocked().is_some() || receiver.retired.is_some()
                || !receiver.servers.iter().any(|s| s.network == network) {
                return Err(701);
            }
            let stop = call.action() == Action::Stop;
            let reply = transport::execute(&mut receiver.session, &Core(&app, &state), network, peer, call, media);
            if reply.is_ok() && (setting || stop) { receiver.revision = receiver.revision.wrapping_add(1); }
            reply
        })
    })
}

pub(super) async fn maintain(app: &AppHandle) {
    let state = app.state::<AppState>();
    let _admission = state.playback_command_lock.lock().await;
    let player = Core(app, &state);
    let snapshot = player.snapshot();
    let mut receiver = state.cast_receiver.state();
    if let Some(key) = receiver.retired.take() {
        if snapshot.playback_key.as_deref() == Some(&key) && !snapshot.source_loading {
            let _ = player.command(Command::Stop);
        }
    } else if let Some(session) = receiver.session.as_mut().filter(|s| s.active()) {
        if snapshot.playback_key.as_deref() != Some(&session.key) {
            receiver.retire_session();
        } else if let Some(reason) = session.stall_reason(snapshot.is_buffering) {
            log::warn!("DLNA receiver stopped reason={reason} generation={} playing={} buffering={} speed={:.2} position_s={:.3} duration_s={:.3} buffered_to_s={:.3} ahead_s={:.3}",
                session.generation, snapshot.is_playing, snapshot.is_buffering, snapshot.speed,
                snapshot.position, snapshot.duration, snapshot.buffered_position,
                (snapshot.buffered_position - snapshot.position).max(0.0));
            session.finish(4, snapshot.duration);
            let _ = player.command(Command::Stop);
        }
    }
}

// mpv's event thread must never wait for playback admission or the command worker.
pub(crate) fn ready(app: AppHandle, generation: u64, key: String, seekable: bool) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let _admission = state.playback_command_lock.lock().await;
        let mut receiver = state.cast_receiver.state();
        let player = Core(&app, &state);
        if let Some(session) = receiver.session.as_mut().filter(|s| s.matches(generation, &key)) {
            let snapshot = player.snapshot();
            if state.playback_load_coordinator.current() != generation
                || snapshot.playback_key.as_deref() != Some(&key) { return; }
            if session.ready(&player, seekable).is_err() {
                session.finish(4, snapshot.duration);
                let _ = player.command(Command::Stop);
            } else {
                let snapshot = state.playback_state.update(|s| s.receiver_navigation = session.navigation());
                crate::commands::playback::emit_playback_snapshot(&app, &snapshot);
            }
        }
    });
}

pub(crate) fn ended(app: AppHandle, generation: u64, key: String, reason: i32, duration: f64) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let _admission = state.playback_command_lock.lock().await;
        let mut receiver = state.cast_receiver.state();
        if let Some(session) = receiver.session.as_mut().filter(|s| s.matches(generation, &key)) {
            let player = Core(&app, &state);
            if state.playback_load_coordinator.current() != generation
                || player.snapshot().playback_key.as_deref() != Some(&key) { return; }
            session.finish(reason, duration);
            player.clear();
        }
    });
}
