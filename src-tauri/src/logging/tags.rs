use log::{Level, LevelFilter, Log, Metadata};

// Keep display names and terminal filters independent of Rust's module layout.
// Explicit targets (e.g. power events from the player) pass through unchanged.
pub(super) fn source_tag(target: &str) -> &str {
    let mut path = target.split("::");
    match path.next() {
        Some("soia_protocol") => return "soia::remote",
        // Previously displayed as soia::mpv::handle and soia::mpv::event_loop.
        Some("soia") if target == "soia::mpv" || target.starts_with("soia::mpv::") => {}
        Some("soia_lib") => {}
        _ => return target,
    }
    match (path.next(), path.next(), path.next()) {
        (Some("mpv"), Some("stream_https"), _) => "soia::stream",
        (Some("mpv" | "core" | "playback_source"), _, _)
        | (Some("commands"), Some("playback" | "now_playing" | "navigation"), _) => "soia::player",
        (Some("media_gateway"), _, _) => "soia::gateway",
        (Some("network"), Some("protocols"), Some("smb")) => "soia::smb",
        (Some("network"), Some("protocols"), Some("dlna")) => "soia::dlna",
        (Some("network"), _, _) => "soia::network",
        (Some("remote_control"), _, _) => "soia::remote",
        (Some("store"), _, _) | (Some("commands"), Some("persistence"), _) => "soia::store",
        (Some("ytdlp"), _, _) => "soia::ytdlp",
        (Some("audio_output"), _, _) | (Some("commands"), Some("audio"), _) => "soia::audio",
        (Some("casting"), _, _) | (Some("commands"), Some("casting"), _) => "soia::cast",
        (Some("commands"), Some("playlist"), _) => "soia::playlist",
        (Some("check_update"), _, _) => "soia::update",
        _ => "soia",
    }
}

pub(super) fn terminal_filter(filters: &str) -> (env_logger::Logger, LevelFilter) {
    let mut builder = env_logger::Builder::new();
    let mut mpv_targets = vec!["mpv"];
    let mut directives = Vec::new();
    for directive in filters.split(',').map(str::trim) {
        let (target, suffix) = directive.split_at(directive.find('=').unwrap_or(directive.len()));
        if target.starts_with("mpv::") {
            // A native prefix like ffmpeg/video contains env_logger's regex
            // separator. Register such targets directly when a level is given.
            if target.contains('/') {
                if let Some(level) = suffix.strip_prefix('=').and_then(|s| s.trim().parse().ok()) {
                    builder.filter_module(target, level);
                    mpv_targets.push(target);
                    continue;
                }
            }
            mpv_targets.push(target.split('/').next().unwrap_or(target));
        }
        directives.push(format!("{}{suffix}", source_tag(target)));
    }
    builder.parse_filters(&directives.join(","));
    for target in ["reqwest", "hyper", "hyper_util", "tauri_plugin_updater"] {
        builder.filter_module(target, LevelFilter::Warn);
    }
    let terminal = builder.build();
    // libmpv has one subscription for all modules. Include verbose overrides
    // for individual prefixes, then let the terminal filter each record.
    let mpv_level = Level::iter().filter(|&level| {
        mpv_targets.iter().any(|target| {
            terminal.enabled(&Metadata::builder().target(target).level(level).build())
        })
    }).last().map(|level| level.to_level_filter()).unwrap_or(LevelFilter::Off);
    (terminal, mpv_level)
}
