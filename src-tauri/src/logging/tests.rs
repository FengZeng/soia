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
    let text = format!("https://user:{}@example.org/{}", "secret".repeat(4000), "片".repeat(6000));
    let line = format_line(Level::Info, "mpv::stream", &text);
    assert!(line.contains("https://[redacted]@example.org/片"));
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
        log::debug!(target: "reqwest", "dependency-debug");
        mpv_message("v", "demux", "verbose-file-only");
        mpv_message("info", "stream", "https://host/stream/private?key=private");
        LOGGER.set_level(Level::Error);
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
        .env("RUST_LOG", "info")
        .output().unwrap();
    let terminal = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{terminal}");
    let file = fs::read_to_string(temp.path().join("soia.log")).unwrap();
    for line in ["shared-info", "[i] [mpv::stream] https://host/stream/[redacted]", "shared-error"] {
        assert!(file.contains(line) && terminal.contains(line), "missing {line}");
    }
    assert!(file.contains("[d] [soia::logging::tests] file-only-debug"));
    assert!(file.contains("[d] [mpv::demux] verbose-file-only"));
    assert!(!terminal.contains("file-only-debug") && !terminal.contains("verbose-file-only"));
    assert!(terminal.contains("terminal-only") && !file.contains("terminal-only"));
    assert!(!file.contains("dependency-debug") && !file.contains("private"));
    assert!(file.contains("before-panic") && file.contains("[e] [soia::panic]"));
    assert!(file.contains("test-panic token=[redacted]"));
    assert!(!temp.path().join("soia.prev.log").exists());
}
