use tauri::Manager;

// mpv's log only sees the local seek after a cast. Keep the receiver's decision
// separately in development builds, without URLs, titles or device identifiers.
pub(super) fn log_dlna_autoplay(app: &tauri::AppHandle, message: String) {
    log::info!("casting: DLNA {message}");
    if cfg!(debug_assertions) {
        let Ok(directory) = app.path().app_log_dir() else { return; };
        let timestamp = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
        tauri::async_runtime::spawn_blocking(move || {
            use std::io::Write;

            let path = directory.join("dlna-autoplay.log");
            if path.metadata().is_ok_and(|meta| meta.len() >= 256 * 1024) {
                let _ = std::fs::rename(&path, directory.join("dlna-autoplay.prev.log"));
            }
            if let Ok(mut log) = std::fs::OpenOptions::new().append(true).create(true).open(path) {
                let _ = log.write_all(format!("{timestamp} {message}\n").as_bytes());
            }
        });
    }
}
