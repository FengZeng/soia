//! Separate bounded queues keep slow disks and redirected stderr from
//! blocking playback, the libmpv event reader, or each other.
use super::file::LogFile;
use super::format_line;
use log::Level;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const QUEUE_SIZE: usize = 2048;
const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

enum Message {
    Line(Arc<str>),
    Flush { panic: Option<String>, done: SyncSender<()> },
}

pub(super) struct LogWriter {
    sender: SyncSender<Message>,
    dropped: Arc<AtomicUsize>,
    failed: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

enum Output {
    File(LogFile),
    JsonLines(LogFile),
    Terminal,
}

impl Output {
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        match self {
            Self::File(file) | Self::JsonLines(file) => file.write_line(line),
            Self::Terminal => writeln!(io::stderr().lock(), "{line}"),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::File(file) | Self::JsonLines(file) => file.flush(),
            Self::Terminal => io::stderr().flush(),
        }
    }
}

impl LogWriter {
    pub(super) fn file(dir: &Path) -> io::Result<(PathBuf, Self)> {
        Self::open(dir, "soia", "log", Output::File)
    }

    pub(super) fn diagnostics(dir: &Path) -> io::Result<(PathBuf, Self)> {
        Self::open(dir, "playback", "jsonl", Output::JsonLines)
    }

    fn open(dir: &Path, name: &str, suffix: &str, output: fn(LogFile) -> Output) -> io::Result<(PathBuf, Self)> {
        // Reuse numbered slots for concurrent instances, never rotate a live log.
        let mut path = dir.join(format!("{name}.{suffix}"));
        let mut instance = 1;
        let file = loop {
            match LogFile::open(&path) {
                Ok(file) => break file,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    instance += 1;
                    path = dir.join(format!("{name}.{instance}.{suffix}"));
                }
                Err(error) => return Err(error),
            }
        };
        Ok((path, Self::start(&format!("{name}-log"), output(file))?))
    }

    pub(super) fn terminal() -> io::Result<Self> {
        Self::start("soia-stderr", Output::Terminal)
    }

    fn start(name: &str, output: Output) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_SIZE);
        let dropped = Arc::new(AtomicUsize::new(0));
        let count = dropped.clone();
        let failed = Arc::new(AtomicBool::new(false));
        let stopped = failed.clone();
        let name = name.to_owned();
        let thread = thread::Builder::new().name(name.clone()).spawn(move || {
            if let Err(error) = run(output, receiver, &count) {
                // Publish failure even when the diagnostic itself blocks on stderr.
                stopped.store(true, Ordering::Release);
                // Logging through the facade here would enqueue to ourselves.
                let _ = writeln!(io::stderr(), "{name} stopped: {error}");
            }
        })?;
        Ok(Self { sender, dropped, failed, thread })
    }

    pub(super) fn active(&self) -> bool {
        !self.failed.load(Ordering::Acquire) && !self.thread.is_finished()
    }

    pub(super) fn enqueue(&self, line: Arc<str>) {
        if let Err(TrySendError::Full(_)) = self.sender.try_send(Message::Line(line)) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Only shutdown or a panic waits for I/O. Bound both the time to get a
    // barrier into a saturated queue and the wait for its acknowledgement.
    pub(super) fn flush(&self, panic: Option<String>) {
        let deadline = Instant::now() + FLUSH_TIMEOUT;
        let (done, ack) = mpsc::sync_channel(1);
        let mut barrier = Message::Flush { panic, done };
        loop {
            match self.sender.try_send(barrier) {
                Ok(()) => break,
                Err(TrySendError::Full(message)) if Instant::now() < deadline => {
                    barrier = message;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return,
            }
        }
        let _ = ack.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

fn run(mut output: Output, receiver: Receiver<Message>, dropped: &AtomicUsize) -> io::Result<()> {
    let mut next_flush: Option<Instant> = None;
    loop {
        let message = match next_flush {
            Some(deadline) => receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let mut done = None;
        match message {
            Ok(Message::Line(line)) => {
                output.write_line(&line)?;
                let now = Instant::now();
                if now < *next_flush.get_or_insert(now + FLUSH_INTERVAL) {
                    continue;
                }
            }
            Ok(Message::Flush { panic, done: ack }) => {
                if let Some(line) = panic {
                    output.write_line(&line)?;
                }
                done = Some(ack);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return output.flush(),
        }
        let lost = dropped.swap(0, Ordering::Relaxed);
        if lost > 0 {
            let line = if matches!(output, Output::JsonLines(_)) {
                serde_json::json!({"schema":1,"event":"diagnostics.dropped","level":"warn",
                    "ts":chrono::Utc::now().to_rfc3339(),"count":lost}).to_string()
            } else {
                format_line(Level::Warn, "soia", &format!("Queue full, dropped {lost} log messages"))
            };
            output.write_line(&line)?;
        }
        output.flush()?;
        if let Some(ack) = done {
            let _ = ack.send(());
        }
        next_flush = None;
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn playback_report_and_disk_have_identical_json_even_with_another_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (path, writer) = LogWriter::diagnostics(dir.path()).unwrap();
        let (second, _other) = LogWriter::diagnostics(dir.path()).unwrap();
        assert_ne!(path, second);
        let writer = Arc::new(writer);
        let queue = writer.clone();
        let diagnostics = crate::diagnostics::PlaybackDiagnostics::new(
            move |record| queue.enqueue(record.line), "1.2.3", None, None,
        );
        diagnostics.requested(1, "https://example.org/private", None, None);
        diagnostics.shutdown();
        writer.flush(None);
        let jsonl = fs::read_to_string(path).unwrap();
        assert_eq!(jsonl, diagnostics.report());
        assert!(!jsonl.contains("private"));
        for line in jsonl.lines() {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(row["schema"], 1);
        }
    }

    #[test]
    fn json_lines_keep_their_suffix_and_queue_warnings_are_parseable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("playback.jsonl");
        let file = LogFile::open(&path).unwrap();
        let (sender, receiver) = mpsc::sync_channel(2);
        let (done, _) = mpsc::sync_channel(1);
        sender.send(Message::Line(r#"{"event":"test"}"#.into())).unwrap();
        sender.send(Message::Flush { panic: None, done }).unwrap();
        drop(sender);
        run(Output::JsonLines(file), receiver, &AtomicUsize::new(12)).unwrap();
        let _next_run = LogFile::open(&path).unwrap();
        let contents = fs::read_to_string(dir.path().join("playback.prev.jsonl")).unwrap();
        let events = contents.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).collect::<Vec<_>>();
        assert_eq!(events[1]["event"], "diagnostics.dropped");
        assert_eq!(events[1]["count"], 12);
    }

    #[test]
    fn reports_dropped_lines_when_a_full_queue_drains() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("soia.log");
        let file = LogFile::open(&path).unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        let (start, gate) = mpsc::channel();
        let dropped = Arc::new(AtomicUsize::new(0));
        let count = dropped.clone();
        let thread = thread::spawn(move || {
            gate.recv().unwrap();
            run(Output::File(file), receiver, &count).unwrap();
        });
        let writer = LogWriter { sender, dropped, failed: Arc::new(AtomicBool::new(false)), thread };
        writer.enqueue("first".into());
        writer.enqueue("second".into());
        assert_eq!(writer.dropped.load(Ordering::Relaxed), 1);
        start.send(()).unwrap();
        writer.flush(None);
        let text = fs::read_to_string(path).unwrap();
        assert!(text.starts_with("first\n"));
        assert!(text.contains("dropped 1 log messages"));
        assert!(!text.contains("second"));
    }

    #[test]
    fn rotation_failure_disables_the_writer_without_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let logger = crate::logging::Logger::new("warn,soia::player=debug");
        assert!(logger.file.set(LogWriter::file(dir.path()).unwrap()).is_ok());
        let (path, writer) = logger.active_file().unwrap();
        assert_eq!(logger.mpv_filter(Level::Trace as usize), "all=trace");
        fs::create_dir(path.with_extension("prev.log")).unwrap();
        // A blocked terminal must not keep a failed file writer or its
        // verbose mpv subscription active.
        let stderr = io::stderr().lock();
        writer.enqueue("x".repeat(10 * 1024 * 1024 - 1).into());
        writer.enqueue("rotate".into());
        writer.flush(None);
        let deadline = Instant::now() + Duration::from_secs(2);
        while writer.active() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        let stopped = !writer.active();
        drop(stderr);
        assert!(stopped);
        assert!(logger.active_file().is_none());
        assert_eq!(logger.mpv_filter(Level::Trace as usize), "all=warn");
        assert_eq!(fs::metadata(path).unwrap().len(), 10 * 1024 * 1024);
    }
}
