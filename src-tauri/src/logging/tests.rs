use super::*;
use std::fs;
use std::process::Command;

#[test]
fn recognizes_settings_and_legacy_mpv_levels() {
    for level in Level::iter() {
        assert_eq!(parse_level(level_name(level)), Some(level));
    }
    assert_eq!(parse_level("all= warning "), Some(Level::Warn));
    assert_eq!(parse_level("V"), Some(Level::Info));
    assert_eq!(parse_level("invalid"), None);
}

#[test]
fn preserves_utf8_and_redacts_before_truncating() {
    let text = format!("https://user:{}@example.org/path {}", "secret".repeat(4000), "片".repeat(6000));
    let line = format_line(Level::Info, "mpv::stream", &text);
    assert!(line.contains("https://example.org 片"));
    assert!(line.ends_with("… [truncated]"));
    assert!(!line.contains("secret"));
}

#[test]
fn concurrent_writers_use_different_files() {
    let dir = tempfile::tempdir().unwrap();
    let (first, a) = LogWriter::file(dir.path()).unwrap();
    let (second, b) = LogWriter::file(dir.path()).unwrap();
    a.enqueue("one".into());
    b.enqueue("two".into());
    b.flush(None);
    a.flush(None);
    assert_eq!(first, dir.path().join("soia.log"));
    assert_eq!(second, dir.path().join("soia.2.log"));
    assert_eq!(fs::read_to_string(first).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(second).unwrap(), "two\n");
}

// The facade, environment filters and panic hook are process-wide. Exercise
// them in a child so the rest of the test suite keeps its own logging state.
#[test]
fn routes_rust_and_mpv_and_flushes_on_panic() {
    const CHILD_DIR: &str = "SOIA_TEST_LOG_CHILD_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        init();
        assert!(LOGGER.file.set(LogWriter::file(Path::new(&dir)).unwrap()).is_ok());
        LOGGER.set_level(Level::Trace);
        assert_eq!(mpv_msg_level(), "all=trace");
        // Hold stderr while another thread logs. The file must still drain.
        let lock = std::io::stderr().lock();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            mpv_message("info", "demux", "slow-terminal");
            LOGGER.active_file().unwrap().1.flush(None);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert!(fs::read_to_string(file_path().unwrap()).unwrap().contains("slow-terminal"));
        drop(lock);

        log::debug!("file-only-debug");
        log::info!("shared-info");
        log::info!(target: "soia_lib::mpv::event_loop", "ready");
        log::info!(target: "soia_lib::mpv::handle", "config loaded");
        log::info!(target: "soia::power", "wake lock");
        log::info!(target: "soia::audio", "output ready");
        log::debug!(target: "soia_lib::media_gateway::range", "gateway-debug");
        log::debug!(target: "reqwest", "dependency-debug");
        mpv_message("v", "demux", "verbose-file-only");
        mpv_message("info", "stream", "https://host/stream/private?key=private");
        let old_revision = filter_revision();
        LOGGER.set_level(Level::Trace);
        assert_eq!(filter_revision(), old_revision);
        LOGGER.set_level(Level::Error);
        assert_ne!(filter_revision(), old_revision);
        assert_eq!(mpv_msg_level(), "all=info");
        mpv_message("info", "stream", "terminal-only");
        log::error!("shared-error");
        log::logger().flush();
        log::error!("before-panic");
        let _ = std::panic::catch_unwind(|| panic!("test-panic token=private"));
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "logging::tests::routes_rust_and_mpv_and_flushes_on_panic", "--nocapture"])
        .env(CHILD_DIR, temp.path())
        .env("RUST_LOG", "info,soia::gateway=debug")
        .output().unwrap();
    let terminal = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{terminal}");
    let file = fs::read_to_string(temp.path().join("soia.log")).unwrap();
    for line in [
        "shared-info", "[i] [mpv::stream] https://host", "shared-error",
        "[soia::player] ready", "[soia::player] config loaded",
        "[soia::power] wake lock", "[soia::audio] output ready", "[soia::gateway] gateway-debug",
    ] {
        assert!(file.contains(line) && terminal.contains(line), "missing {line}");
    }
    assert!(file.contains("[d] [soia] file-only-debug"));
    assert!(file.contains("[d] [mpv::demux] verbose-file-only"));
    assert!(!terminal.contains("file-only-debug") && !terminal.contains("verbose-file-only"));
    assert!(terminal.contains("terminal-only") && !file.contains("terminal-only"));
    assert!(!file.contains("dependency-debug") && !file.contains("private"));
    assert!(file.contains("before-panic") && file.contains("[e] [soia::panic]"));
    assert!(file.contains("test-panic token=[redacted]"));
    assert!(terminal.contains("test-panic token=[redacted]") && !terminal.contains("private"));
    assert!(!temp.path().join("soia.prev.log").exists());
}

#[test]
fn short_tags_group_related_modules_and_preserve_native_sources() {
    for (target, expected) in [
        ("soia_lib", "soia"),
        ("soia_lib::mpv::event_loop", "soia::player"),
        ("soia_lib::mpv::handle", "soia::player"),
        ("soia::mpv::event_loop", "soia::player"),
        ("soia::mpv::handle", "soia::player"),
        ("soia_lib::mpv::stream_https", "soia::stream"),
        ("soia_lib::commands::playback", "soia::player"),
        ("soia_lib::media_gateway::http::stream", "soia::gateway"),
        ("soia_lib::network::protocols::smb::netbios", "soia::smb"),
        ("soia_lib::network::protocols::dlna", "soia::dlna"),
        ("soia_lib::commands::audio", "soia::audio"),
        ("soia::power", "soia::power"),
        ("mpv::ffmpeg/video", "mpv::ffmpeg/video"),
        ("reqwest::connect", "reqwest::connect"),
    ] {
        assert_eq!(source_tag(target), expected);
    }
}

#[test]
fn terminal_filters_use_display_tags_and_subscribe_to_native_overrides() {
    let logger = Logger::new("warn,soia::player=debug,mpv::demux=trace,mpv::ffmpeg/video=info");
    let enabled = |name, level| logger.enabled(&Metadata::builder().target(name).level(level).build());
    assert!(enabled("soia_lib::mpv::event_loop", Level::Debug));
    assert!(enabled("soia_lib::mpv::handle", Level::Debug));
    assert!(!enabled("soia::power", Level::Info));
    assert!(enabled("mpv::demux", Level::Trace));
    assert!(enabled("mpv::ffmpeg/video", Level::Info));
    assert!(!enabled("mpv::ffmpeg/audio", Level::Info));
    assert_eq!(logger.mpv_filter(Level::Error as usize), "all=trace");

    let logger = Logger::new("off,soia_lib::mpv=trace");
    assert!(logger.enabled(&Metadata::builder().target("soia_lib::mpv::handle").level(Level::Trace).build()));
    assert!(!logger.enabled(&Metadata::builder().target("soia_lib::commands::playback").level(Level::Trace).build()));
    assert_eq!(logger.mpv_filter(Level::Trace as usize), "all=no");
}


#[test]
fn terminal_keeps_original_module_boundaries_and_regex_filters() {
    fn matches(filters: &str, target: &str, text: &str) -> bool {
        let filter = TerminalFilter::new(filters);
        filter.matches(&Record::builder().target(target).level(Level::Debug)
            .args(format_args!("{text}")).build())
    }

    let bootstrap = "off,soia_lib::app_bootstrap=trace";
    assert!(matches(bootstrap, "soia_lib::app_bootstrap", "start"));
    assert!(!matches(bootstrap, "soia_lib::mpv::handle", "start"));
    assert!(!matches(bootstrap, "soia_lib::logging", "start"));

    let network = "off,soia_lib::network=trace";
    assert!(matches(network, "soia_lib::network::protocols::smb", "scan"));
    assert!(matches(network, "soia_lib::network::protocols::dlna", "scan"));
    assert!(!matches(network, "soia_lib::media_gateway", "scan"));

    for filters in ["off,soia_lib::mpv::handle/START_FILE", "off,soia::mpv::handle=debug/START_FILE"] {
        assert!(matches(filters, "soia_lib::mpv::handle", "START_FILE"));
        assert!(!matches(filters, "soia_lib::mpv::handle", "ignored"));
        assert!(!matches(filters, "soia_lib::mpv::event_loop", "START_FILE"));
    }

    let mixed = "off,soia::player=debug,soia_lib::mpv::handle=warn";
    assert!(matches(mixed, "soia_lib::mpv::event_loop", "start"));
    assert!(!matches(mixed, "soia_lib::mpv::handle", "start"));
    let native = "off,mpv::ffmpeg/video=trace/h264,hevc";
    assert!(matches(native, "mpv::ffmpeg/video", "h264,hevc"));
    assert!(!matches(native, "mpv::ffmpeg/video", "aac"));
}

#[test]
fn diagnostic_links_join_by_run_and_sequence_without_private_data_or_periodic_noise() {
    let dir = tempfile::tempdir().unwrap();
    let logger = Arc::new(Logger::new("warn"));
    let (json_path, json) = LogWriter::diagnostics(dir.path()).unwrap();
    let (path, file) = LogWriter::file(dir.path()).unwrap();
    assert!(logger.diagnostics.set(json).is_ok());
    assert!(logger.file.set((path.clone(), file)).is_ok());
    assert_eq!(logger.mpv_filter(Level::Info as usize), "all=info,cplayer=v,timeline=v,lavf=v,mkv=v,demux=v");
    assert_eq!(logger.mpv_filter(Level::Warn as usize), "all=warn");
    assert_eq!(logger.mpv_filter(Level::Debug as usize), "all=debug");
    assert!(logger.file_for(&Metadata::builder().target("mpv::cplayer").level(Level::Debug).build()).is_none());
    let sink = logger.clone();
    let d = crate::diagnostics::PlaybackDiagnostics::new(move |r| sink.write_diagnostic(r), "1", None, None);
    d.requested(1, "https://example.org/private", None, None);
    d.committed(1, Some(42), Some("private-session"), 1, 0., true, false, false);
    d.opening(1, Some(42));
    d.ready(1, 3, false);
    d.sample(1, "periodic", Default::default());
    d.requested(2, "private-next", None, None);
    d.seek(1, 0., &[], None, std::time::Instant::now());
    logger.file_level.store(Level::Warn as usize, Ordering::Relaxed);
    d.native_signal(42, "seek_failed");
    d.shutdown();
    logger.diagnostics.get().unwrap().flush(None);
    logger.active_file().unwrap().1.flush(None);
    let text = fs::read_to_string(path).unwrap();
    let json = fs::read_to_string(json_path).unwrap();
    assert!(!text.contains("private") && !json.contains("private"));
    assert!(!text.contains("playback.sample") && !text.contains("run.ended"));
    assert!(json.contains("playback.sample") && json.contains("run.ended"));
    assert!(text.contains("event=seek.started session=1 cycle=1 generation=1 entry_id=42 seek_id=1"));
    assert!(text.contains("[w] [soia::diagnostics]") && text.contains("event=mpv.signal"));
    let rows: Vec<serde_json::Value> = json.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    for line in text.lines() {
        let link = line.split_once("[soia::diagnostics] ").unwrap().1;
        let pairs: Vec<_> = link.split_whitespace().map(|v| v.split_once('=').unwrap()).collect();
        let seq = pairs.iter().find(|v| v.0 == "seq").unwrap().1.parse::<usize>().unwrap();
        let row = &rows[seq - 1];
        for (key, value) in pairs {
            assert_eq!(row[key].to_string().trim_matches('"'), value);
        }
    }
}
