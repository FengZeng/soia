use super::*;
use soia_protocol::{CastSnapshotDto, CommandEnvelopeDto, PlaybackCommandDto};

fn stamp() -> CommandStamp {
    CommandStamp { at:Instant::now(), seq:1 }
}

fn recorder() -> PlaybackDiagnostics {
    PlaybackDiagnostics::new(drop, "0.2.15", Some("mpv v0.41.0"), Some("n8.0"))
}

#[test]
fn probe_errors_and_transport_recovery_do_not_imply_playback_failure() {
    let log = Arc::new(recorder());
    log.requested(1, "https://youtube.com/private", None, None);
    log.resolving(1, "media", "local-yt-dlp");
    log.resolved(1, "media", "local-yt-dlp", 15, Ok(2));
    commit(&log, 1);
    log.native_signal(42, "vulkan_decode_queue_unsupported");
    log.decoder(1, "videotoolbox");
    log.ready(1, 25, false);
    let trace: GatewayTrace = log.gateway(1);
    for i in 0..10 {
        trace.response(Some("audio"), None, Some(206), std::time::Duration::ZERO, 0, FetchStats::default());
        trace.youtube_range("audio", i * 100, 100, Some(10), 40, false, false);
    }
    trace.response(Some("video"), None, Some(206), std::time::Duration::from_secs(3), 0, FetchStats::default());
    trace.range_recovery("video", 1200, "reconnect", None);
    trace.youtube_range("video", 1200, 250, Some(12), 32, true, false);
    log.sample(1, "periodic", Sample {
        position: 15.0, buffered: Some(18.0), bytes_per_sec: Some(320.0), drops: Some(2),
        rates: (None, Some(0.0)), cache: (Some(5.0), Some(0.0)),
        ..Default::default()
    });
    log.media_end(1, MediaEnd { position: 20.0, ..Default::default() });
    log.requested(2, "/private", None, None);
    log.committed(2, Some(43), None, 8, 0.0, true, false, false);
    log.native_signal(42, "missing_video_frame");
    let rows = rows(&log);
    let signals = events(&rows, "mpv.signal");
    assert_eq!(signals[0]["terminal"], false);
    assert_eq!(signals[0]["session"], 1);
    assert!(signals[1].get("session").is_none());
    assert_eq!(events(&rows, "gateway.response").len(), 7);
    assert_eq!(events(&rows, "gateway.range").len(), 2);
    let sample = events(&rows, "playback.sample")[0];
    assert_eq!(sample["audio_buffered_s"], 0.0);
    assert!(sample["video_kbps"].is_null());
    let summary = events(&rows, "playback.summary")[0];
    assert_eq!(summary["result"], "ended");
    assert_eq!(summary["hwdec"], "videotoolbox");
    assert_eq!(summary["gateway_requests"], 11);
    assert_eq!(summary["stage"], "ready");
}

fn commit(log: &PlaybackDiagnostics, generation: u64) {
    log.committed(generation, Some(42), Some("private"), 7, 10.0, true, false, false);
    log.opening(generation, Some(42));
}

fn rows(log: &PlaybackDiagnostics) -> Vec<Value> {
    log.report().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn events<'a>(rows: &'a [Value], name: &str) -> Vec<&'a Value> {
    rows.iter().filter(|row| row["event"] == name).collect()
}

#[test]
fn a_retry_retains_session_metrics_without_reporting_failure_or_a_second_startup() {
    let log = Arc::new(recorder());
    let key = "https://youtube.com/watch?v=private";
    log.requested(1, key, Some("private"), None);
    log.requested(1, key, Some("private"), None);
    log.resolved(1, "media", "yt-resolver", 14, Ok(2));
    log.prepared(1, key, 15, false, false);
    commit(&log, 1);
    log.loaded(1, Some(5));
    log.decoder(1, "videotoolbox");
    log.ready(1, 12, false);
    log.seek(1, 25.0, &[], None, Instant::now());
    log.restarted(1, Some(100.0), false, Instant::now());
    log.buffering(1, true, 101.0, 101.1, 50.0);
    log.buffering(1, true, 101.0, 101.1, 0.0);
    log.buffering(1, false, 101.0, 104.0, 1250.0);
    let old = log.gateway(1);
    old.wait(std::time::Duration::from_secs(4));
    old.response(Some("video"), Some("bytes=400-"), Some(403), std::time::Duration::ZERO, 0, FetchStats::default());
    log.interrupted(1, "stream_denied", Some(403), 101.0);
    log.requested(2, key, Some("private"), Some(1));
    log.media_end(1, MediaEnd { reason: 4, error: -13, error_name: "loading_failed",
        position: 101.0, retrying: true, ..Default::default() });
    old.response(None, None, Some(401), std::time::Duration::ZERO, 0, FetchStats::default());
    commit(&log, 2);
    log.loaded(2, Some(8));
    log.ready(2, 23, false);
    log.media_end(2, MediaEnd { position: 180.0, ..Default::default() });
    log.media_end(2, MediaEnd { position: 180.0, ..Default::default() });
    let rows = rows(&log);
    assert_eq!(rows[0]["mpv_version"], "0.41.0");
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row["schema"], 1);
        assert_eq!(row["run_id"], rows[0]["run_id"]);
        assert_eq!(row["seq"], index + 1);
        if index > 0 {
            assert_eq!(row["session"], 1);
            assert!(rows[index-1]["mono_ms"].as_u64() <= row["mono_ms"].as_u64());
        }
    }
    assert_eq!(events(&rows, "playback.requested").len(), 1);
    assert_eq!(events(&rows, "playback.retrying")[0]["continuation_of"], 1);
    assert_eq!(events(&rows, "playback.recovered").len(), 1);
    assert_eq!(events(&rows, "gateway.failed").len(), 1);
    assert_eq!(events(&rows, "gateway.failed")[0]["range_start"], 400);
    assert!(events(&rows, "playback.failed").is_empty());
    let summaries = events(&rows, "playback.summary");
    assert_eq!(summaries.len(), 1);
    let summary = summaries[0];
    assert_eq!(summary["source"], "youtube");
    assert_eq!(summary["result"], "ended");
    assert_eq!(summary["generation"], 2);
    assert_eq!(summary["ready_ms"], 12);
    assert_eq!(summary["load_ms"], 5);
    assert_eq!(summary["retry_count"], 1);
    assert_eq!(summary["recovery_count"], 1);
    assert_eq!(summary["buffering_count"], 1);
    assert_eq!(summary["seek_count"], 1);
    assert_eq!(summary["position_s"], 180.0);
}

#[test]
fn late_events_and_failed_preparation_do_not_close_the_playing_session() {
    let log = recorder();
    log.requested(1, "/private/a.mp4", None, None);
    commit(&log, 1);
    log.requested(2, "soia-webdav://private", None, None);
    log.requested(3, "smb://private", None, None);
    log.requested(2, "/private/b", None, None);
    commit(&log, 2);
    log.finish(3, "failed", "source_preparation_failed");
    log.requested(4, "/private", None, None);
    log.cancel_pending(4);
    log.requested(4, "/private", None, None);
    log.pause(1, true, 34.2);
    log.shutdown();
    let rows = rows(&log);
    let summaries = events(&rows, "playback.summary");
    assert_eq!(summaries.len(), 4);
    for (summary, (generation, result)) in summaries.iter().zip([(2,"superseded"),(3,"failed"),(4,"cancelled"),(1,"stopped")]) {
        assert_eq!(summary["generation"], generation);
        assert_eq!(summary["result"], result);
    }
    assert_eq!(summaries[3]["position_s"], 34.2);
}

#[test]
fn private_input_never_crosses_the_structured_boundary() {
    let log = recorder();
    let key = "https://private:password@private.local/secret?token=private\nforged";
    log.requested(1, key, Some(key), None);
    commit(&log, 1);
    let envelope = CommandEnvelopeDto {
        client_id:key.into(), command_id:key.into(), playback_session_id:Some(key.into()),
        command:PlaybackCommandDto::PlaySource { key:key.into(), title:Some("private".into()) },
    };
    log.command(&envelope, None, 0.0);
    log.command_result(key, key, &Err(soia_protocol::CoreErrorDto::ExecutionFailed { message:key.into() }));
    log.video(1, VideoInfo {
        codec:Some(key), audio_codec:Some(key), hwdec:Some(key), vo:Some(key), ao:Some(key), width:0, height:0, hdr:None,
    });
    let cast = CastSnapshotDto { media_title: Some(key.into()), session_id: Some(key.into()), ..Default::default() };
    log.cast(&cast, true);
    log.cast(&cast, true);
    log.media_end(1, MediaEnd { reason: 4, error: -13, error_name: "loading_failed",
        position: 1.0, mirror: true, ..Default::default() });
    let report = log.report();
    for secret in ["private","password","secret","forged","token="] { assert!(!report.contains(secret)); }
    let rows = rows(&log);
    assert_eq!(events(&rows, "command.requested")[0]["command_id"], events(&rows, "command.rejected")[0]["command_id"]);
    assert_eq!(events(&rows, "cast.changed").len(), 1);
    assert_eq!(events(&rows, "mirror.failed").len(), 1);
    assert!(events(&rows, "playback.failed").is_empty());
    assert!(events(&rows, "playback.summary").is_empty());
    assert_eq!(events(&rows, "playback.checkpoint")[0]["output"], "local_mirror");
}

#[test]
fn report_window_retains_environment_and_last_checkpoint() {
    let log = recorder();
    log.requested(1, "soia-receiver://private", None, None);
    commit(&log, 1);
    for n in 0..REPORT_LINES + 10 { log.pause(1, n % 2 == 0, n as f64); }
    let report = rows(&log);
    assert_eq!(report.len(), REPORT_LINES + 1);
    assert_eq!(report[0]["event"], "run.started");
    assert_eq!(report.last().unwrap()["event"], "playback.checkpoint");
    assert_eq!(report.last().unwrap()["source"], "dlna_receiver");
    assert!(report[1]["seq"].as_u64().unwrap() > 2);
}

#[test]
fn redirects_and_recoverable_errors_are_not_terminal() {
    let log = recorder();
    log.requested(7, "https://example.org/list", None, None);
    commit(&log, 7);
    log.media_end(7, MediaEnd { reason: 5, inserted: 2, ..Default::default() });
    log.opening(7, Some(52));
    log.media_end(7, MediaEnd { reason: 4, error: -13, error_name: "loading_failed", ..Default::default() });
    log.opening(7, Some(53));
    log.media_end(7, MediaEnd { reason: 4, error: -13, error_name: "loading_failed", retrying: true, ..Default::default() });
    log.requested(8, "", None, Some(7));
    log.finish(8, "failed", "retry_preparation_failed");
    let rows = rows(&log);
    assert_eq!(events(&rows, "media.end")[1]["entry_id"], 52);
    assert_eq!(events(&rows, "media.end")[1]["playlist_remaining"], 1);
    assert_eq!(events(&rows, "media.end")[2]["entry_id"], 53);
    assert_eq!(events(&rows, "playback.failed").len(), 1);
    assert_eq!(events(&rows, "playback.summary")[0]["reason"], "retry_preparation_failed");
}

#[test]
fn replay_after_eof_pairs_only_dispatched_seeks_and_resets_cycle_counters() {
    let log = recorder();
    log.requested(1, "/private", None, None);
    commit(&log, 1);
    log.ready(1, 12, false);
    log.progress(1, 59.8, 60.0);
    log.media_end(1, MediaEnd { position: 59.8, synthetic: true, ..Default::default() });
    let command = PlaybackCommandDto::SeekRelative { seconds: -40.0 };
    log.dispatch_seek(&command, "desktop", "cmd1", 60.0, stamp());
    log.seek(1, 60.0, &[], None, Instant::now());
    log.dispatch_seek(&command, "desktop", "cmd2", 50.0, stamp());
    log.seek(1, 50.0, &[], None, Instant::now());
    log.restarted(1, Some(10.3), false, Instant::now());
    log.dispatch_seek(&command, "desktop", "cmd3", 10.3, stamp());
    log.command_result("desktop", "cmd3", &Err(soia_protocol::CoreErrorDto::ExecutionFailed {
        message: "private".into(),
    }));
    log.seek(1, 10.3, &[], None, Instant::now());
    log.restarted(1, Some(0.0), false, Instant::now());
    log.media_end(1, MediaEnd { reason: 2, position: 3.0, ..Default::default() });

    let rows = rows(&log);
    assert_eq!(events(&rows, "playback.replayed")[0]["cycle"], 2);
    assert_eq!(events(&rows, "seek.superseded")[0]["seek_id"], 1);
    let completed = events(&rows, "seek.completed");
    assert_eq!(completed[0]["intent"]["target_s"], 10.0);
    assert_eq!(completed[0]["position_s"], 10.3);
    assert!(completed[1]["intent"].is_null());
    let summaries = events(&rows, "playback.summary");
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0]["seek_count"], 0);
    assert_eq!(summaries[0]["position_s"], 59.8);
    assert_eq!(summaries[1]["duration_s"], 60.0);
    assert_eq!(summaries[1]["seek_count"], 3);
    assert_eq!(summaries[1]["cycle"], 2);
    assert_eq!(summaries[0]["playback_session_id"], summaries[1]["playback_session_id"]);
}

#[test]
fn seek_diagnostics_keep_short_range_reads_after_sampling_and_ignore_prefetch() {
    use std::time::Duration;
    let log = Arc::new(recorder());
    log.requested(1, "https://youtube.com/private", None, None);
    commit(&log, 1);
    log.ready(1, 10, false);
    let mut previous = log.gateway(1);
    previous.begin_read(Some("video"));
    for _ in 0..8 {
        previous.response(Some("video"), None, Some(206), Duration::from_millis(80), 0, FetchStats::default());
    }

    let absolute = PlaybackCommandDto::SeekAbsolute { position: 605.248 };
    log.dispatch_seek(&absolute, "desktop", "first", 9.176, stamp());
    let mut video = log.gateway(1);
    video.begin_read(Some("video"));
    let start = Instant::now();
    log.seek(1, 9.176, &[(0.0, 141.158)], Some("absolute"), start);
    let mut audio = log.gateway(1);
    audio.begin_read(Some("audio"));
    previous.response(Some("video"), Some("bytes=16-"), Some(206), Duration::from_millis(5), 0, FetchStats::default());
    previous.received(start);
    for (trace, offset, delay) in [(&video, "bytes=432109276-", 287), (&audio, "bytes=7198226-", 184)] {
        trace.response(None, Some(offset), Some(206), Duration::from_millis(delay), 0, FetchStats::default());
        trace.received(Instant::now() + Duration::from_millis(delay + 10));
        trace.received(Instant::now() + Duration::from_millis(delay + 100));
    }
    log.restarted(1, Some(605.271), false, start + Duration::from_millis(910));

    let relative = PlaybackCommandDto::SeekRelative { seconds: 5.0 };
    log.dispatch_seek(&relative, "desktop", "second", 607.974, stamp());
    log.seek_adjusted(42, 612.990717, 614.146867);
    log.seek(1, 607.991, &[(0.0, 141.158), (602.135, 674.757)], Some("absolute"), start + Duration::from_secs(2));
    log.seek_adjusted(41, 612.990717, 660.0);
    log.seek_adjusted(42, 303.0, 305.0);
    video.response(Some("video"), None, Some(206), Duration::from_millis(60), 0, FetchStats::default());
    log.restarted(1, Some(614.164), false, start + Duration::from_millis(2024));
    log.media_end(1, MediaEnd { reason: 2, ..Default::default() });
    let rows = rows(&log);
    let replies = events(&rows, "gateway.response");
    assert_eq!(replies.len(), 8);
    assert_eq!(replies[6]["seek_id"], 1);
    assert_eq!(replies[7]["seek_id"], 1);
    assert_eq!(events(&rows, "gateway.first_byte").len(), 2);
    let completions = events(&rows, "seek.completed");
    let first = completions[0];
    assert_eq!(first["network_required"], true);
    assert_eq!(first["cache_hit"], false);
    assert_eq!(first["gateway_reads"], 2);
    assert!(first["video_ttfb_ms"].as_u64().unwrap() >= 297);
    assert!(first["audio_ttfb_ms"].as_u64().unwrap() >= 194);
    let second = completions[1];
    assert_eq!(second["network_required"], false);
    assert_eq!(second["cache_hit"], true);
    assert_eq!(second["gateway_reads"], 0);
    assert_eq!(second["hr_seek"], "absolute");
    assert_eq!(second["mpv_adjusted_target_s"], 614.146867);
    assert!(second["video_ttfb_ms"].is_null());
    assert!((second["position_error_s"].as_f64().unwrap() - 1.19).abs() < 1e-6);
    let summary = events(&rows, "playback.summary")[0];
    assert_eq!(summary["seek_cache_hit_count"], 1);
    assert_eq!(summary["seek_cache_miss_count"], 1);
    assert_eq!(summary["seek_max_ms"], 910);
    assert_eq!(summary["seek_avg_ms"], 467.0);
}

#[test]
fn interrupted_or_unobserved_seeks_do_not_invent_cache_hits_or_timings() {
    let log = Arc::new(recorder());
    log.requested(1, "/private", None, None);
    commit(&log, 1);
    let now = Instant::now();
    let command = PlaybackCommandDto::SeekAbsolute { position: 20.0 };
    log.dispatch_seek(&command, "desktop", "old", 1.0, stamp());
    log.seek(1, 1.0, &[(0.0, 10.0)], None, now);
    let mut late = log.gateway(1);
    late.begin_read(Some("audio"));
    log.dispatch_seek(&command, "desktop", "new", 2.0, stamp());
    log.seek(1, 2.0, &[], None, now);
    late.received(now);
    log.restarted(1, None, false, now);
    log.seek(1, 2.0, &[], None, now);
    log.shutdown();
    let rows = rows(&log);
    let event = events(&rows, "seek.completed")[0];
    for key in ["cache_hit", "network_required", "audio_ttfb_ms", "position_error_s", "hr_seek"] {
        assert!(event[key].is_null(), "{key}");
    }
    let summary = events(&rows, "playback.summary")[0];
    assert_eq!(summary["seek_count"], 3);
    assert_eq!(summary["seek_completed_count"], 1);
    assert_eq!(summary["seek_cache_unknown_count"], 1);
    assert_eq!(summary["seek_cache_hit_count"], 0);
    assert!(summary["dropped_frames"].is_null());
}

#[test]
fn sampling_schedule_follows_ready_buffering_pause_and_steady_state() {
    use std::time::Duration;
    let mut schedule = SampleSchedule::default();
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    assert!(!schedule.due(start, false, false));
    schedule.ready(start, false);
    for i in 0..=60 {
        assert_eq!(schedule.due(at(i), false, false), matches!(i, 5|10|15|20|25|30|60));
    }
    schedule.schedule(at(61), true);
    assert!(!schedule.due(at(62), false, true));
    assert!(schedule.due(at(63), true, true));
    assert!(schedule.due(at(65), false, true));
    schedule.schedule(at(66), false);
    assert!(!schedule.due(at(96), true, false));
    assert!(schedule.due(at(97), false, false));
}

#[test]
fn render_samples_keep_pre_seek_drops_and_separate_missing_from_zero() {
    let log = recorder();
    log.requested(1, "/private", None, None);
    commit(&log, 1);
    log.ready(1, 0, false);
    log.sample(1, "ready", Sample {
        drops: Some(4), speed: Some(2.0), source_fps: Some(60.0), display_fps: Some(120.0),
        avsync_s: Some(-0.012), ..Default::default()
    });
    log.sample(1, "speed_changed", Sample { speed: Some(3.0), drops: Some(4), ..Default::default() });
    log.before_seek(Some(13));
    log.seek(1, 3.0, &[], None, Instant::now());
    log.sample(1, "seek_start", Sample::default());
    log.restarted(1, Some(10.0), false, Instant::now());
    log.sample(1, "seek_end", Sample { drops: Some(2), ..Default::default() });
    log.sample(1, "periodic", Sample { speed: Some(f64::NAN), avsync_s: Some(f64::INFINITY), ..Default::default() });
    log.sample(1, "end", Sample { drops: Some(3), ..Default::default() });
    log.media_end(1, MediaEnd::default());
    let rows = rows(&log);
    let samples = events(&rows, "playback.sample");
    assert!(samples[0]["dropped_frames_delta"].is_null());
    assert_eq!(samples[0]["avsync_ms"], -12.0);
    assert_eq!(samples[1]["dropped_frames_delta"], 0);
    assert_eq!(samples[2]["dropped_frames_delta"], 9);
    assert_eq!(samples[3]["dropped_frames_delta"], 2);
    assert!(samples[3]["sample_interval_ms"].is_number());
    assert!(samples[4]["avsync_ms"].is_null());
    assert!(samples[4]["dropped_frames_delta"].is_null());
    assert!(samples[5]["dropped_frames_delta"].is_null());
    let summary = events(&rows, "playback.summary")[0];
    assert_eq!(summary["dropped_frames"], 16);
    assert_eq!(summary["speed"], 3.0);
    assert_eq!(summary["source_fps"], 60.0);
    assert_eq!(summary["display_fps"], 120.0);
    assert_eq!(summary["max_abs_avsync_ms"], 12.0);
}

#[test]
fn desync_requests_a_single_sample_only_for_the_matching_entry_and_cycle() {
    let log = recorder();
    log.requested(1, "/private", None, None);
    commit(&log, 1);
    log.ready(1, 0, false);
    log.native_signal(41, "av_desync");
    assert!(!log.take_desync_sample(1));
    log.native_signal(42, "av_desync");
    assert!(!log.take_desync_sample(2));
    assert!(log.take_desync_sample(1));
    assert!(!log.take_desync_sample(1));
    log.native_signal(42, "av_desync");
    log.media_end(1, MediaEnd::default());
    log.seek(1, 0.0, &[], None, Instant::now());
    assert!(!log.take_desync_sample(1));
    log.shutdown();
    let rows = rows(&log);
    let summaries = events(&rows, "playback.summary");
    assert_eq!(summaries[0]["av_desync_count"], 2);
    assert_eq!(summaries[1]["av_desync_count"], 0);
}

#[test]
fn configured_seek_policy_is_independent_of_early_or_late_native_evidence() {
    let log = recorder();
    log.requested(1, "/private", None, None);
    commit(&log, 1);
    let command = PlaybackCommandDto::SeekAbsolute { position: 70.562 };
    log.dispatch_seek(&command, "desktop", "cmd1", 0.0, stamp());
    log.hr_seek_observed(42, 70.562164);
    log.seek(1, 0.0, &[], Some("default"), Instant::now());
    log.restarted(1, Some(70.58), false, Instant::now());
    log.dispatch_seek(&command, "desktop", "cmd2", 0.0, stamp());
    log.seek(1, 0.0, &[], Some("private"), Instant::now());
    log.hr_seek_observed(41, 70.562164);
    log.hr_seek_observed(42, 11.0);
    log.restarted(1, None, false, Instant::now());
    log.hr_seek_observed(42, 70.562164);
    log.hr_seek_observed(42, 70.562164);
    let rows = rows(&log);
    let completed = events(&rows, "seek.completed");
    assert_eq!(completed[0]["hr_seek"], "default");
    assert_eq!(completed[0]["hr_seek_observed"], true);
    assert_eq!(completed[0]["hr_seek_target_s"], 70.562164);
    assert!(completed[1]["hr_seek"].is_null());
    assert!(completed[1]["hr_seek_observed"].is_null());
    let late = events(&rows, "seek.hr_observed");
    assert_eq!(late.len(), 1);
    assert_eq!(late[0]["seek_id"], 2);
}

#[test]
fn frame_totals_handle_resets_and_do_not_count_a_previous_replay() {
    let log = recorder();
    log.requested(1, "/private", None, None);
    commit(&log, 1);
    log.native_signal(42, "vulkan_decode_queue_unsupported");
    log.native_signal(42, "vulkan_decode_queue_unsupported");
    log.native_signal(42, "missing_video_frame");
    for (trigger, drops) in [("ready", Some(2)), ("periodic", Some(4)), ("end", Some(1))] {
        log.sample(1, trigger, Sample { drops, ..Default::default() });
    }
    log.media_end(1, MediaEnd::default());
    log.seek(1, 0.0, &[], None, Instant::now());
    log.sample(1, "seek_start", Sample { drops: Some(1), ..Default::default() });
    log.restarted(1, Some(0.0), true, Instant::now());
    log.sample(1, "seek_end", Sample { drops: Some(3), ..Default::default() });
    log.shutdown();
    let rows = rows(&log);
    let summaries = events(&rows, "playback.summary");
    assert_eq!(summaries[0]["dropped_frames"], 5);
    assert_eq!(summaries[0]["decoder_probe_failures"], json!(["vulkan_decode_queue_unsupported"]));
    assert!(summaries[0]["seek_avg_ms"].is_null());
    assert!(summaries[0]["seek_max_ms"].is_null());
    assert_eq!(summaries[1]["dropped_frames"], 2);
    assert_eq!(summaries[1]["paused"], true);
    let samples = events(&rows, "playback.sample");
    assert_eq!(samples[3]["seek_id"], samples[4]["seek_id"]);
    assert_eq!(samples[3]["seek_id"], 1);
}

#[test]
fn replay_reads_before_seek_are_retained_and_previous_cycle_is_ignored() {
    let log = Arc::new(recorder());
    log.requested(1, "https://youtube.com/private", None, None);
    commit(&log, 1);
    let mut old = log.gateway(1);
    old.begin_read(Some("video"));
    log.media_end(1, MediaEnd::default());
    log.dispatch_seek(&PlaybackCommandDto::SeekAbsolute { position: 10.0 }, "desktop", "replay", 90.0, stamp());
    let mut current = log.gateway(1);
    current.begin_read(Some("video"));
    current.response(Some("video"), None, Some(206), std::time::Duration::ZERO, 0, FetchStats::default());
    current.received(Instant::now());
    log.seek(1, 90.0, &[(70.0, 90.0)], None, Instant::now());
    old.response(Some("video"), None, Some(403), std::time::Duration::ZERO, 0, FetchStats::default());
    log.restarted(1, Some(10.0), false, Instant::now());
    log.shutdown();
    let rows = rows(&log);
    assert_eq!(events(&rows, "gateway.first_byte")[0]["cycle"], 2);
    assert!(events(&rows, "gateway.failed").is_empty());
    assert!(events(&rows, "seek.completed")[0]["video_ttfb_ms"].is_number());
    assert_eq!(events(&rows, "playback.summary")[1]["gateway_requests"], 1);
}

#[test]
fn failed_reads_and_keep_open_last_frame_do_not_hide_a_stalled_seek() {
    use std::time::Duration;
    let log = Arc::new(recorder());
    log.requested(1, "https://youtube.com/private", None, None);
    commit(&log, 1);
    log.ready(1, 0, false);
    log.progress(1, 81.82, 1456.441);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let fail = |track| {
        let mut read = log.gateway(1);
        read.begin_read(Some(track));
        let mut stats = FetchStats::default();
        for _ in 0..4 {
            stats.error = Some("connection_reset");
            stats.retry(Duration::from_millis(500));
        }
        stats.error = Some("connection_reset");
        stats.gateway_status = Some(502);
        read.response(Some(track), Some("bytes=1200-"), None, Duration::from_millis(2030), 0, stats);
    };
    log.dispatch_seek(&PlaybackCommandDto::SeekAbsolute { position: 754.94 }, "desktop", "a", 81.82, stamp());
    log.seek(1, 81.82, &[(0., 90.)], Some("default"), start);
    fail("audio");
    for ms in [4999, 5000, 8000] { log.seek_waiting(1, at(ms)); }
    log.dispatch_seek(&PlaybackCommandDto::SeekAbsolute { position: 779.040575 }, "desktop", "b", 81.82, stamp());
    log.seek(1, 81.82, &[], Some("default"), at(27145));
    fail("video");
    log.native_signal(42, "seek_failed");
    log.native_signal(42, "partial_file");
    log.restarted(1, Some(1456.441), true, at(29183));
    log.seek(1, 1456.441, &[], None, at(29184));
    log.restarted(1, Some(1456.441), true, at(29184));
    log.media_end(1, MediaEnd { position: 1456.441, synthetic: true, ..Default::default() });
    let rows = rows(&log);
    let failures = events(&rows, "gateway.failed");
    assert_eq!(failures[0]["track"], "audio");
    assert!(failures[0]["status"].is_null());
    assert_eq!(failures[0]["gateway_status"], 502);
    assert_eq!(failures[0]["last_retry_reason"], "connection_reset");
    assert_eq!(failures[1]["seek_id"], 2);
    assert_eq!(events(&rows, "seek.timeout").len(), 1);
    assert_eq!(events(&rows, "seek.timeout")[0]["elapsed_ms"], 5000);
    assert_eq!(events(&rows, "seek.superseded")[0]["elapsed_ms"], 27145);
    assert_eq!(events(&rows, "seek.completed")[0]["landing"], "mismatch");
    assert_eq!(events(&rows, "seek.completed")[1]["landing"], "internal");
    assert_eq!(events(&rows, "seek.unconfirmed")[0]["seek_id"], 2);
    assert_eq!(events(&rows, "playback.unexpected_eof")[0]["seek_id"], 2);
    assert!(events(&rows, "playback.ended").is_empty());
    let summary = events(&rows, "playback.summary")[0];
    assert_eq!(summary["result"], "interrupted");
    assert_eq!(summary["reason"], "unexpected_eof");
    assert_eq!(summary["eof_evidence"], "gateway_failure_after_seek");
    assert_eq!(summary["mpv_signals"], json!(["seek_failed", "partial_file"]));
    assert_eq!(summary["user_seek_count"], 2);
    assert_eq!(summary["seek_count"], 3);
    assert_eq!(summary["seek_mismatch_count"], 1);
    assert_eq!(summary["seek_resumed_count"], 0);
    assert_eq!(summary["seek_wait_ms"], 29183);
    assert_eq!(summary["seek_superseded_max_ms"], 27145);
    assert_eq!(summary["seek_max_ms"], 2038);
    assert_eq!(summary["gateway_retry_count"], 8);
    assert_eq!(summary["gateway_retry_delay_ms"], 4000);
    assert_eq!(summary["last_failed_track"], "video");
}

#[test]
fn paused_restart_requires_forward_progress_and_an_intentional_end_is_not_an_interruption() {
    let log = recorder();
    log.requested(1, "local", None, None);
    commit(&log, 1);
    log.ready(1, 0, false);
    log.progress(1, 12., 90.);
    log.dispatch_seek(&PlaybackCommandDto::SeekAbsolute { position: 25. }, "desktop", "a", 12., stamp());
    log.seek(1, 12., &[], None, Instant::now());
    log.restarted(1, Some(25.), true, Instant::now());
    log.progress(1, 25.25, 90.);
    log.pause(1, false, 25.25);
    log.progress(1, 25.5, 90.);
    log.progress(1, 25.75, 90.);
    log.dispatch_seek(&PlaybackCommandDto::SeekAbsolute { position: 90. }, "desktop", "b", 25.75, stamp());
    log.seek(1, 25.75, &[], None, Instant::now());
    log.restarted(1, Some(90.), true, Instant::now());
    log.media_end(1, MediaEnd { position: 90., synthetic: true, ..Default::default() });
    let rows = rows(&log);
    let resumed = events(&rows, "seek.resumed");
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0]["position_s"], 25.5);
    assert_eq!(events(&rows, "playback.summary")[0]["result"], "ended");
    assert!(events(&rows, "playback.unexpected_eof").is_empty());
}

#[test]
fn eof_after_an_accurate_restart_without_progress_retains_the_user_seek() {
    for live in [false, true] {
        let log = recorder();
        log.requested(1, "local", None, None);
        log.committed(1, Some(42), None, 1, 0., true, false, live);
        log.ready(1, 0, false);
        log.progress(1, 0., 1456.441);
        log.dispatch_seek(&PlaybackCommandDto::SeekAbsolute { position: 546. }, "desktop", "c", 0., stamp());
        log.seek(1, 0., &[], None, Instant::now());
        log.restarted(1, Some(546.), false, Instant::now());
        log.seek(1, 546., &[], None, Instant::now());
        log.restarted(1, Some(1456.441), true, Instant::now());
        log.media_end(1, MediaEnd { position: 1456.441, synthetic: true, ..Default::default() });
        let rows = rows(&log);
        let summary = events(&rows, "playback.summary")[0];
        assert_eq!(summary["reason"], if live { "eof" } else { "unexpected_eof" });
        if !live { assert_eq!(summary["eof_seek_id"], 1); }
    }
}

#[test]
fn display_hints_distinguish_mode_estimate_and_ceiling_and_reset_on_change() {
    let log = recorder();
    log.requested(1, "local", None, None);
    commit(&log, 1);
    log.set_display_rates(Some(0.), Some(120.));
    log.sample(1, "ready", Sample::default());
    log.sample(1, "periodic", Sample { estimated_display_fps: Some(58.), ..Default::default() });
    log.set_display_rates(Some(60.), Some(120.));
    log.sample(1, "periodic", Sample { estimated_display_fps: Some(58.), ..Default::default() });
    log.sample(1, "periodic", Sample { display_fps: Some(59.94), decoder_drops: Some(7), ..Default::default() });
    log.set_display_rates(None, None);
    log.sample(1, "end", Sample::default());
    log.shutdown();
    let rows = rows(&log);
    let samples = events(&rows, "playback.sample");
    assert!(samples[0]["display_fps"].is_null());
    assert_eq!(samples[0]["display_max_fps"], 120.);
    assert_eq!(samples[1]["display_fps_source"], "mpv_estimated");
    assert_eq!(samples[2]["display_fps_source"], "system_mode");
    assert_eq!(samples[2]["display_fps"], 60.);
    assert_eq!(samples[3]["display_fps_source"], "mpv");
    assert_eq!(samples[3]["display_fps"], 59.94);
    assert!(samples[4]["display_fps"].is_null());
    assert_eq!(events(&rows, "playback.summary")[0]["last_decoder_frame_drop_count"], 7);
}

#[test]
fn seek_timing_joins_command_early_get_timeline_frame_restart_and_progress() {
    use std::time::Duration;
    let log = Arc::new(recorder());
    log.requested(1, "local", None, None);
    commit(&log, 1);
    log.ready(1, 10, false);
    let envelope = CommandEnvelopeDto {
        client_id:"private-client".into(), command_id:"private-id".into(), playback_session_id:None,
        command:PlaybackCommandDto::SeekAbsolute { position: 4485.545905 },
    };
    let request = log.command(&envelope, None, 6.36);
    log.dispatch_seek(&envelope.command, &envelope.client_id, &envelope.command_id, 6.36, request);
    let mut video = log.gateway(1);
    video.begin_read(Some("video"));
    let at = Instant::now();
    log.seek(1, 6.36, &[(0., 12.)], Some("default"), at);
    video.response(Some("video"), Some("bytes=120-"), Some(206), Duration::ZERO, 0, FetchStats::default());
    video.received(Instant::now());
    let mut audio = log.gateway(1);
    audio.begin_read(Some("audio"));
    audio.received(Instant::now());
    log.seek_milestone(42, 4485.545905, at, SeekMilestone::TimelineDone, Instant::now());
    log.seek_milestone(42, 4485.545905, at, SeekMilestone::FirstFrame, Instant::now());
    log.restarted(1, Some(4485.6), false, Instant::now());
    log.progress(1, 4485.7, 20874.93);
    let rows = rows(&log);
    let reads = events(&rows, "gateway.read_started");
    assert_eq!(reads.len(), 2);
    assert!(reads[0]["seq"].as_u64() < events(&rows, "seek.started")[0]["seq"].as_u64());
    assert_eq!(reads[0]["read_id"], 1);
    assert_eq!(reads[1]["read_id"], 2);
    assert_eq!(events(&rows, "gateway.response")[0]["read_id"], 1);
    assert_eq!(events(&rows, "gateway.first_byte")[1]["read_id"], 2);
    let completed = &events(&rows, "seek.completed")[0]["timing"];
    assert!(completed["resumed_ms"].is_null());
    let timing = &events(&rows, "seek.resumed")[0]["timing"];
    assert_eq!(timing["basis"], "command");
    assert_eq!(timing["command_seq"], events(&rows, "command.requested")[0]["seq"]);
    assert_eq!(timing["origin_mono_ms"], events(&rows, "command.requested")[0]["mono_ms"]);
    assert_eq!(timing["video_request_ms"], reads[0]["offset_ms"]);
    assert_eq!(timing["audio_first_byte_ms"], events(&rows, "gateway.first_byte")[1]["offset_ms"]);
    let points = ["dispatch_ms","video_request_ms","seek_start_ms","video_first_byte_ms",
        "audio_request_ms","audio_first_byte_ms","timeline_done_ms","first_frame_ms","restart_ms","resumed_ms"];
    let times = points.map(|key| timing[key].as_u64().unwrap());
    assert!(times.is_sorted());
    assert!(!log.report().contains("private"));
}

#[test]
fn cached_seek_never_invents_a_phase_and_late_observations_cannot_cross_seeks() {
    use std::time::Duration;
    let log = recorder();
    log.requested(1, "local", None, None);
    commit(&log, 1);
    let command = PlaybackCommandDto::SeekAbsolute { position: 30.0 };
    let request = stamp();
    log.dispatch_seek(&command, "desktop", "a", 10., request);
    let queued = Instant::now();
    let at = |ms| queued + Duration::from_millis(ms);
    log.seek(1, 10., &[(0., 60.)], None, at(7));
    log.seek_milestone(41, 30., queued, SeekMilestone::FirstFrame, at(9));
    log.seek_milestone(42, 31., queued, SeekMilestone::FirstFrame, at(9));
    log.restarted(1, Some(30.), false, at(27));
    log.seek_milestone(42, 30., queued, SeekMilestone::FirstFrame, at(28));
    log.seek_milestone(42, 30., queued, SeekMilestone::FirstFrame, at(29));
    log.seek_milestone(42, 30., queued, SeekMilestone::TimelineDone, at(2028));
    log.dispatch_seek(&command, "desktop", "b", 20., stamp());
    log.seek(1, 20., &[], None, at(50));
    log.seek_milestone(42, 30., queued, SeekMilestone::FirstFrame, at(51));
    log.restarted(1, Some(30.), false, at(60));
    let rows = rows(&log);
    let completed = events(&rows, "seek.completed");
    assert_eq!(completed[0]["elapsed_ms"], 20);
    for event in completed {
        for key in ["timeline_done_ms", "video_request_ms", "audio_first_byte_ms", "first_frame_ms"] {
            assert!(event["timing"][key].is_null(), "{key}");
        }
    }
    let updates = events(&rows, "seek.timing_updated");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["seek_id"], 1);
    let timing = &updates[0]["timing"];
    assert_eq!(timing["first_frame_ms"].as_u64().unwrap() - timing["restart_ms"].as_u64().unwrap(), 1);
}

#[test]
fn internal_seek_does_not_replace_pending_user_timing() {
    let log = recorder();
    log.requested(1, "local", None, None);
    commit(&log, 1);
    log.dispatch_seek(&PlaybackCommandDto::SeekAbsolute { position: 30. }, "desktop", "a", 0., stamp());
    let queued = Instant::now();
    log.seek(1, 0., &[], None, queued);
    log.restarted(1, Some(30.), true, Instant::now());
    log.seek(1, 30., &[], None, Instant::now());
    log.restarted(1, Some(30.), false, Instant::now());
    log.seek_milestone(42, 30., queued, SeekMilestone::FirstFrame, Instant::now());
    log.progress(1, 30.1, 60.);
    let rows = rows(&log);
    let resumed = events(&rows, "seek.resumed")[0];
    assert_eq!(resumed["seek_id"], 1);
    assert_eq!(resumed["timing"]["basis"], "command");
    assert!(resumed["timing"]["resumed_ms"].is_number());
    assert!(resumed["timing"]["first_frame_ms"].is_null());
    assert!(events(&rows, "seek.timing_updated").is_empty());
}

#[test]
fn denied_youtube_refresh_preserves_session_and_uses_native_timing_for_resume() {
    use std::time::Duration;
    let log = Arc::new(recorder());
    let key = "https://youtube.com/private";
    log.requested(9, key, None, None);
    commit(&log, 9);
    log.ready(9, 138, false);
    log.gateway(9).response(Some("video"), None, Some(403), Duration::from_millis(726), 0, FetchStats::default());
    log.interrupted(9, "stream_denied", Some(403), 4801.2);
    log.requested(10, key, None, Some(9));
    log.prepared(10, key, 6253, false, false);
    log.committed(10, Some(43), None, 2, 4801.2, true, false, false);
    log.opening(10, Some(43));
    log.loaded(10, Some(1015));
    let base = Instant::now();
    let at = |ms| base + Duration::from_millis(ms);
    log.seek(10, 0., &[], None, base);
    log.seek_milestone(42, 4801.2, base, SeekMilestone::FirstFrame, at(15));
    log.seek_milestone(43, 4801.2, base, SeekMilestone::TimelineDone, at(787));
    log.seek_milestone(43, 4801.2, base, SeekMilestone::FirstFrame, at(1058));
    log.restarted(10, Some(4801.266667), false, at(1070));
    log.ready(10, 1070, false);
    log.progress(10, 4811.16, 20874.93);
    log.media_end(10, MediaEnd { reason:2, position:5507.66, ..Default::default() });
    let rows = rows(&log);
    let timing = &events(&rows, "seek.completed")[0]["timing"];
    assert_eq!(timing["basis"], "native_seek");
    assert!(timing["command_seq"].is_null() && timing["dispatch_ms"].is_null());
    assert_eq!(timing["timeline_done_ms"], 787);
    assert_eq!(timing["first_frame_ms"], 1058);
    assert_eq!(timing["restart_ms"], 1070);
    assert!(events(&rows, "seek.resumed").is_empty());
    let summary = events(&rows, "playback.summary")[0];
    assert_eq!(summary["session"], 9);
    assert_eq!(summary["generation"], 10);
    assert_eq!(summary["user_seek_count"], 0);
    assert_eq!(summary["recovery_count"], 1);
    assert_eq!(summary["result"], "stopped");
}
