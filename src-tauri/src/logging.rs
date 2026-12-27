//! Rust and libmpv share one formatter and one file writer. RUST_LOG only
//! filters the terminal; the in-app log level can change at runtime.
mod file;
mod redact;
mod tags;
mod worker;
#[cfg(all(test, any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod tests;

use crate::mpv::MpvHandle;
use chrono::Local;
use log::{Level, Log, Metadata, Record};
pub(crate) use redact::{safe_origin, sanitize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use tauri::Manager;
use tags::{source_tag, TerminalFilter};
use worker::LogWriter;

const MAX_LINE_BYTES: usize = 16 * 1024;

static LOGGER: LazyLock<Logger> = LazyLock::new(|| {
    Logger::new(&std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
});

struct Logger {
    terminal: TerminalFilter,
    filter_revision: AtomicUsize,
    stderr: Option<LogWriter>,
    file: OnceLock<(PathBuf, LogWriter)>,
    diagnostics: OnceLock<LogWriter>,
    file_level: AtomicUsize,
}

impl Logger {
    fn new(filters: &str) -> Self {
        Self {
            terminal: TerminalFilter::new(filters),
            filter_revision: AtomicUsize::new(0),
            stderr: LogWriter::terminal().ok(),
            file: OnceLock::new(),
            diagnostics: OnceLock::new(),
            file_level: AtomicUsize::new(Level::Info as usize),
        }
    }

    fn write_diagnostic(&self, record: crate::diagnostics::DiagnosticRecord) {
        if let Some(writer) = self.diagnostics.get().filter(|writer| writer.active()) {
            writer.enqueue(record.line);
        }
        if let Some(link) = record.link {
            let level = match record.level { "error" => Level::Error, "warn" => Level::Warn, _ => Level::Info };
            if level as usize <= self.file_level.load(Ordering::Relaxed) {
                if let Some((_, writer)) = self.active_file() {
                    writer.enqueue(format_line(level, "soia::diagnostics", &link).into());
                }
            }
        }
    }

    fn active_file(&self) -> Option<&(PathBuf, LogWriter)> {
        self.file.get().filter(|(_, writer)| writer.active())
    }

    fn file_for(&self, metadata: &Metadata<'_>) -> Option<&LogWriter> {
        if metadata.level() as usize > self.file_level.load(Ordering::Relaxed) {
            return None;
        }
        // Verbose dependency logs can include full request headers and payloads.
        let module = metadata.target().split("::").next();
        if metadata.level() > Level::Warn && !matches!(module, Some("soia" | "soia_lib" | "soia_core" | "soia_protocol" | "mpv")) {
            return None;
        }
        self.active_file().map(|(_, writer)| writer)
    }

    fn set_level(&self, level: Level) {
        if self.file_level.swap(level as usize, Ordering::Relaxed) != level as usize {
            self.filter_revision.fetch_add(1, Ordering::Release);
        }
        let mut max_level = self.terminal.filter();
        if self.active_file().is_some() {
            max_level = max_level.max(level.to_level_filter());
        }
        log::set_max_level(max_level);
    }

    fn mpv_filter(&self, file_level: usize) -> &'static str {
        let file_level = if self.active_file().is_some() { file_level } else { 0 };
        // Subscribe once at the more verbose of the two destinations. Each
        // destination still filters independently when the message arrives.
        let level = Level::iter().filter(|&level| {
            level as usize <= file_level || level <= self.terminal.mpv_level
        }).last();
        match level {
            Some(Level::Trace) => "all=trace",
            Some(Level::Debug) => "all=debug",
            // Seek queue, timeline completion and first-frame observations
            // are verbose in libmpv. File and terminal filters still apply.
            Some(Level::Info) if file_level == Level::Info as usize
                && self.diagnostics.get().is_some_and(LogWriter::active) =>
                "all=info,cplayer=v,timeline=v,lavf=v,mkv=v,demux=v",
            Some(Level::Info) => "all=info",
            Some(Level::Warn) => "all=warn",
            Some(Level::Error) => "all=error",
            None => "all=no",
        }
    }
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.file_for(metadata).is_some() || self.terminal.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        let file = self.file_for(record.metadata());
        let terminal = self.terminal.matches(record);
        if file.is_none() && !terminal {
            return;
        }
        let line: Arc<str> = format_line(record.level(), source_tag(record.target()), &record.args().to_string()).into();
        if let Some(writer) = file {
            writer.enqueue(line.clone());
        }
        if terminal {
            if let Some(writer) = &self.stderr {
                writer.enqueue(line);
            } else {
                let _ = writeln!(std::io::stderr(), "{line}");
            }
        }
    }

    fn flush(&self) {
        flush_diagnostics();
        if let Some((_, writer)) = self.active_file() {
            writer.flush(None);
        }
        if let Some(writer) = &self.stderr {
            writer.flush(None);
        }
    }
}

fn format_line(level: Level, source: &str, text: &str) -> String {
    let tag = match level {
        Level::Error => 'e',
        Level::Warn => 'w',
        Level::Info => 'i',
        Level::Debug => 'd',
        Level::Trace => 't',
    };
    let time = Local::now().format("%H:%M:%S%.3f");
    let text = sanitize(text);
    let mut line = format!("{time} [{tag}] [{source}] {text}");
    // Bound queued memory after redaction, so a limit inside user:password@host
    // can never leave an incomplete credential for the sanitizer to miss.
    if line.len() > MAX_LINE_BYTES {
        let mut end = MAX_LINE_BYTES;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str("… [truncated]");
    }
    line
}

pub(crate) fn init() {
    if log::set_logger(&*LOGGER).is_err() {
        let _ = writeln!(std::io::stderr(), "Could not install Soia logger");
        return;
    }
    log::set_max_level(LOGGER.terminal.filter());
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        flush_diagnostics();
        let raw = info.to_string();
        let line = format_line(Level::Error, "soia::panic", &raw);
        if let Some((_, writer)) = LOGGER.active_file() {
            writer.flush(Some(line.clone()));
        }
        // The previous hook prints the original payload, including credentials.
        if sanitize(&raw) == raw {
            previous(info);
        } else if let Some(writer) = &LOGGER.stderr {
            writer.flush(Some(line));
        } else {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    }));
}

pub(crate) fn write_diagnostic(record: crate::diagnostics::DiagnosticRecord) {
    LOGGER.write_diagnostic(record);
}

fn flush_diagnostics() {
    if let Some(writer) = LOGGER.diagnostics.get().filter(|writer| writer.active()) {
        writer.flush(None);
    }
}

pub(crate) fn start_file(app: &tauri::AppHandle) {
    let level = resolve_level(app, None);
    let dir = match app.path().app_log_dir() {
        Ok(dir) => dir,
        Err(error) => {
            log::warn!("Could not locate log directory: {error}");
            return;
        }
    };
    let result = LogWriter::file(&dir);
    match result {
        Ok(writer) => {
            let _ = LOGGER.file.set(writer);
            LOGGER.set_level(level);
            log::info!(
                "Soia {} started on {} {} ({})",
                env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH,
                Local::now().format("%Y-%m-%d %:z")
            );
        }
        Err(error) => log::warn!("Could not start file logging: {error}"),
    }
    match LogWriter::diagnostics(&dir) {
        Ok((_, writer)) => { let _ = LOGGER.diagnostics.set(writer); }
        Err(error) => log::warn!("Could not start playback diagnostics: {error}"),
    }
}

pub(crate) fn file_path() -> Option<&'static Path> {
    LOGGER.active_file().map(|(path, _)| path.as_path())
}

// Called from the existing playback poll loop until the file writer stops.
// Only take the player lock on failure. Shutdown can hold it while joining us.
pub(crate) fn check_file_writer(app: &tauri::AppHandle) -> bool {
    let Some((_, writer)) = LOGGER.file.get() else { return false };
    if writer.active() {
        return true;
    }
    let state = app.state::<crate::AppState>();
    let Ok(mpv) = state.mpv_player.try_lock() else { return true };
    log::set_max_level(LOGGER.terminal.filter());
    if let Err(error) = crate::mpv_set_option_string_checked(&mpv, "msg-level", mpv_msg_level()) {
        log::warn!("Failed to restore terminal log level: {error}");
    }
    false
}

fn parse_level(value: &str) -> Option<Level> {
    let raw = value.split_once('=').map(|(_, suffix)| suffix).unwrap_or(value);
    match raw.trim().to_ascii_lowercase().as_str() {
        "error" | "err" => Some(Level::Error),
        "warn" | "warning" => Some(Level::Warn),
        "info" | "v" | "verbose" => Some(Level::Info),
        "debug" => Some(Level::Debug),
        "trace" => Some(Level::Trace),
        _ => None,
    }
}

pub(crate) fn resolve_level(app: &tauri::AppHandle, configured: Option<&str>) -> Level {
    configured.and_then(parse_level).or_else(|| {
        crate::store::ui_state_store::load_setting_value(app, "SOIA_LOG_LEVEL")
            .ok().flatten().as_deref().and_then(parse_level)
    }).unwrap_or(Level::Info)
}

pub(crate) fn level_name(level: Level) -> &'static str {
    match level {
        Level::Error => "Error",
        Level::Warn => "Warn",
        Level::Info => "Info",
        Level::Debug => "Debug",
        Level::Trace => "Trace",
    }
}

pub(crate) fn filter_revision() -> usize {
    LOGGER.filter_revision.load(Ordering::Acquire)
}

pub(crate) fn mpv_msg_level() -> &'static str {
    LOGGER.mpv_filter(LOGGER.file_level.load(Ordering::Relaxed))
}

pub(crate) fn apply_level(mpv: &MpvHandle, level: Level) -> Result<(), String> {
    let filter = LOGGER.mpv_filter(level as usize);
    // The writer may have failed since the last update. The desired filter
    // computed now cannot tell us which value mpv is actually using.
    crate::mpv_set_option_string_checked(mpv, "msg-level", filter)?;
    LOGGER.set_level(level);
    Ok(())
}

pub(crate) fn mpv_message(level: &str, prefix: &str, text: &str) {
    let level = match level {
        "fatal" | "error" => Level::Error,
        "warn" => Level::Warn,
        "v" | "debug" => Level::Debug,
        "trace" => Level::Trace,
        _ => Level::Info,
    };
    log::log!(target: &format!("mpv::{prefix}"), level, "{text}");
}
