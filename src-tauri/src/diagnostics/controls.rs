use super::{PlaybackDiagnostics, State};
use serde_json::json;
use soia_protocol::{CastSnapshotDto, CommandEnvelopeDto, CommandResultDto, CoreErrorDto, PlaybackCommandDto};
use std::time::Instant;
use std::sync::atomic::Ordering;

pub(crate) struct VideoInfo<'a> {
    pub codec: Option<&'a str>,
    pub audio_codec: Option<&'a str>,
    pub hwdec: Option<&'a str>,
    pub vo: Option<&'a str>,
    pub ao: Option<&'a str>,
    pub width: i64,
    pub height: i64,
    pub hdr: Option<bool>,
}

// Even property strings must not become an unbounded channel for metadata.
fn decoder(value: &str) -> &'static str {
    match value {
        "no" | "none" => "no",
        "videotoolbox" | "videotoolbox-copy" => "videotoolbox",
        "vulkan" | "vulkan-copy" => "vulkan",
        "mediacodec" | "mediacodec-copy" => "mediacodec",
        "vaapi" | "vaapi-copy" => "vaapi",
        "d3d11va" | "d3d11va-copy" => "d3d11va",
        "dxva2" | "dxva2-copy" => "dxva2",
        "nvdec" | "nvdec-copy" => "nvdec",
        "vdpau" | "vdpau-copy" => "vdpau",
        _ => "other",
    }
}

fn known<'a>(value: Option<&str>, choices: &[&'a str]) -> Option<&'a str> {
    value.map(|v| choices.iter().copied().find(|&name| name == v).unwrap_or("other"))
}

impl PlaybackDiagnostics {
    pub(crate) fn command(&self, envelope: &CommandEnvelopeDto, generation: Option<u64>, position: f64) -> super::CommandStamp {
        use PlaybackCommandDto::*;
        let (name, value) = match &envelope.command {
            SeekAbsolute { position } => ("seek_absolute", json!({"target_s":position})),
            SeekRelative { seconds } => ("seek_relative", json!({"delta_s":seconds,"target_s":(position + seconds).max(0.0)})),
            SetPaused { paused } => ("set_paused", json!({"paused":paused})),
            SetSpeed { speed } => ("set_speed", json!({"speed":speed})),
            SetVolume { volume } => ("set_volume", json!({"volume":volume})),
            SetMuted { muted } => ("set_muted", json!({"muted":muted})),
            SelectAudioTrack { track_id } => ("select_audio", json!({"track_id":track_id})),
            SelectSubtitleTrack { track_id } => ("select_subtitle", json!({"track_id":track_id})),
            DisableSubtitles => ("disable_subtitles", json!({})),
            PlaySource { .. } => ("play_source", json!({})),
            Previous => ("previous", json!({})),
            Next => ("next", json!({})),
            Stop => ("stop", json!({})),
        };
        let mut state = self.lock();
        let State { output, active, pending, replay, .. } = &mut *state;
        let target = match generation {
            Some(g) => pending.as_ref().filter(|s| s.generation == g),
            None if matches!(envelope.command, SeekAbsolute { .. } | SeekRelative { .. }) =>
                active.as_ref().or(replay.as_ref()).or(pending.as_ref()),
            None => active.as_ref().or(pending.as_ref()),
        };
        let at = Instant::now();
        output.write_at(target, "command.requested", json!({
            "command":name, "args":value, "position_s":position,
            "client":if envelope.client_id == "desktop" { "desktop" } else { "remote" },
            "client_id":output.alias(&envelope.client_id), "command_id":output.alias(&envelope.command_id),
            "requested_session_id":envelope.playback_session_id.as_deref().map(|id| output.alias(id)),
        }), at);
        super::CommandStamp { at, seq:output.seq }
    }

    pub(crate) fn command_result(&self, client: &str, id: &str, result: &Result<CommandResultDto, CoreErrorDto>) {
        let mut state = self.lock();
        let reason = result.as_ref().err().map(|err| match err {
            CoreErrorDto::StalePlaybackSession { .. } => "stale_session",
            CoreErrorDto::InvalidCommand { .. } => "invalid_command",
            CoreErrorDto::NavigationFailed { .. } => "navigation_failed",
            CoreErrorDto::RemotePermissionDenied { .. } => "permission_denied",
            _ => "execution_failed",
        });
        let event = if result.is_ok() { "command.accepted" } else { "command.rejected" };
        let State { output, active, replay, .. } = &mut *state;
        if result.is_err() {
            if let Some(s) = active.as_mut().or(replay.as_mut()) {
                if s.seek_intent.as_ref().and_then(|seek| seek.intent.as_ref()).is_some_and(|intent|
                    intent["command_id"] == output.alias(id) && intent["client_id"] == output.alias(client)) {
                    s.seek_intent = None;
                    s.drops.before_seek = None;
                }
            }
        }
        // Completion may be delivered after a subsequent load. Join by command
        // and client ID rather than assigning it to the currently playing file.
        output.write(None, event, json!({"command_id":output.alias(id), "client_id":output.alias(client),
            "revision":result.as_ref().ok().map(|r| r.applied_snapshot_revision), "reason":reason}));
    }

    pub(crate) fn cast(&self, cast: &CastSnapshotDto, authoritative: bool) {
        let mut state = self.lock();
        let mut change = json!({"phase":cast.phase,"protocol":cast.device.as_ref().map(|d| &d.protocol),
            "cast_id":cast.session_id.as_deref().map(|id| state.output.alias(id)),
            "error":cast.last_error.as_ref().map(|e| &e.code), "receiver_active":authoritative});
        if state.casting.as_ref() == Some(&change) { return; }
        state.casting = Some(change.clone());
        // Position changes on every receiver poll. Include it in transitions
        // without turning every poll into a new transition.
        if authoritative {
            change["receiver_position_s"] = json!(cast.position);
            change["receiver_duration_s"] = json!(cast.duration);
        }
        let State { output, active, .. } = &mut *state;
        if let Some(s) = active.as_mut().filter(|s| s.output != "receiver") {
            s.output = if authoritative { "local_mirror" } else { "local" };
        }
        output.write(active.as_ref(), "cast.changed", change);
    }

    pub(crate) fn pause(&self, generation: u64, paused: bool, position: f64) {
        if let Some((out, s)) = self.lock().session(generation) {
            s.paused = Some(paused);
            s.update_activity(Instant::now());
            s.position = Some(position);
            out.write(Some(s), "pause.changed", json!({"paused":paused,"position_s":position,"origin":"mpv"}));
        }
    }

    // Progress is best effort. Never queue a diagnostic per video frame.
    pub(crate) fn progress(&self, generation: u64, position: f64, duration: f64) {
        let Ok(mut state) = self.state.try_lock() else { return };
        let State { active, output, .. } = &mut *state;
        if let Some(s) = active.as_mut().filter(|s| s.generation == generation) {
            if position.is_finite() && position >= 0.0 { s.position = Some(position); }
            if duration.is_finite() && duration > 0.0 { s.duration = Some(duration); }
            if s.paused == Some(false) && s.seeking.is_none() && s.buffering.is_none() {
                if let Some(id) = s.health.progress(position, duration) {
                    s.last_read_error = None;
                    let timing = s.seeks.user_timing.as_mut().filter(|t| t.id == id).map(|t| {
                        t.resumed = Some(Instant::now());
                        t.json(output)
                    });
                    output.write(Some(s), "seek.resumed", json!({"seek_id":id,"position_s":position,"timing":timing}));
                }
            }
        }
    }

    pub(crate) fn buffering(&self, generation: u64, buffering: bool, position: f64, buffered: f64, bytes_per_sec: f64) {
        if let Some((out, s)) = self.lock().session(generation) {
            if s.buffering.is_some() == buffering { return; }
            let mut details = json!({"position_s":position, "buffered_s":(buffered-position).max(0.0),
                "download_bytes_per_sec":bytes_per_sec});
            s.position = Some(position);
            if let Some(start) = s.buffering.take() {
                let elapsed = start.elapsed().as_millis();
                s.buffering_ms += elapsed;
                details["elapsed_ms"] = json!(elapsed);
                out.write(Some(s), "buffering.ended", details);
            } else {
                s.buffering = Some(Instant::now());
                s.stalls += 1;
                out.write(Some(s), "buffering.started", details);
            }
            s.update_activity(Instant::now());
        }
    }

    // The mpv log reader runs independently from START_FILE processing.
    // Keep an unmatched ID for a later join, never guess the current session.
    pub(crate) fn native_signal(&self, entry: i64, reason: &'static str) {
        let mut state = self.lock();
        let State { output, active, .. } = &mut *state;
        let mut session = active.as_mut().filter(|s| s.entry == Some(entry));
        let mut details = json!({"entry_id":entry, "reason":reason, "terminal":false});
        if let Some(s) = session.as_deref_mut() {
            if !s.signals.contains(&reason) { s.signals.push(reason); }
            if matches!(reason, "seek_failed" | "http_bad_gateway" | "demux_resync" | "partial_file" | "packet_read_failed") {
                s.last_read_error = Some(Instant::now());
            }
            details["observed_seek_id"] = json!(s.seeking.as_ref().map(|seek| seek.id));
            details["position_s"] = json!(s.position);
            if reason == "av_desync" {
                s.desync_count += 1;
                s.desync_pending = true;
                details["speed"] = json!(s.speed);
                self.desync_pending.store(true, Ordering::Release);
            }
            if reason == "vulkan_decode_queue_unsupported" && !s.probe_failures.contains(&reason) {
                s.probe_failures.push(reason);
            }
        }
        output.write(session.as_deref(), "mpv.signal", details);
    }

    pub(crate) fn take_desync_sample(&self, generation: u64) -> bool {
        if !self.desync_pending.load(Ordering::Acquire) { return false; }
        let mut state = self.lock();
        let Some(s) = state.active.as_mut().filter(|s| s.generation == generation) else { return false };
        self.desync_pending.store(false, Ordering::Relaxed);
        std::mem::take(&mut s.desync_pending)
    }

    pub(crate) fn decoder(&self, generation: u64, raw: &str) {
        if let Some((out, s)) = self.lock().session(generation) {
            let next = decoder(raw);
            if s.hwdec == Some(next) { return; }
            let previous = s.hwdec.replace(next);
            let event = if previous.is_some_and(|d| d != "no") && next == "no" {
                "decoder.fallback"
            } else { "decoder.selected" };
            out.write(Some(s), event, json!({"previous":previous,"hwdec":next}));
        }
    }

    pub(crate) fn video(&self, generation: u64, info: VideoInfo<'_>) {
        if let Some(hwdec) = info.hwdec { self.decoder(generation, hwdec); }
        if let Some((out, s)) = self.lock().session(generation) {
            let video = json!({
                "codec":known(info.codec, &["h264","hevc","av1","vp9","vp8","mpeg4","mpeg2video","prores","mjpeg"]),
                "audio_codec":known(info.audio_codec, &["aac","mp3","flac","opus","vorbis","ac3","eac3","dts","truehd","alac","pcm_s16le"]),
                "vo":known(info.vo, &["gpu","gpu-next","libmpv","mediacodec_embed","null","dmabuf-wayland"]),
                "ao":known(info.ao, &["coreaudio","audiounit","wasapi","pipewire","pulse","alsa","opensles","audiotrack","aaudio","null"]),
                "width":info.width, "height":info.height, "hdr":info.hdr,
            });
            s.video = Some(video.clone());
            out.write(Some(s), "media.output", video);
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn surface(&self, event: &'static str, width: u32, height: u32) {
        let mut state = self.lock();
        let State { output, active, .. } = &mut *state;
        output.write(active.as_ref(), event, json!({"width":width,"height":height}));
    }
}
