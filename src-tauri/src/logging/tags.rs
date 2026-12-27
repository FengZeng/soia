use log::{Level, LevelFilter, Log, Metadata, Record};

// Keep display names and terminal filters independent of Rust's module layout.
// Explicit targets (e.g. power events from the player) pass through unchanged.
pub(super) fn source_tag(target: &str) -> &str {
    let mut path = target.split("::");
    match path.next() {
        Some("soia_protocol") => return "soia::remote",
        // Previously displayed as soia::mpv::handle and soia::mpv::event_loop.
        Some("soia") if target == "soia::mpv" || target.starts_with("soia::mpv::") => {}
        Some("soia_lib" | "soia_core") => {}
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

pub(super) struct TerminalFilter {
    env: env_logger::Logger,
    // Only needed when a Rust module and its displayed tag differ.
    soia_prefixes: Vec<String>,
    pub(super) mpv_level: LevelFilter,
}

impl TerminalFilter {
    pub(super) fn new(filters: &str) -> Self {
        let mut builder = env_logger::Builder::new();
        let mut mpv_targets = vec!["mpv"];
        let mut directives = Vec::new();
        let mut soia_prefixes = Vec::new();
        let mut parts = filters.split(',');
        while let Some(directive) = parts.next() {
            let directive = directive.trim();
            // A slash in a native target is part of its name. All other
            // slashes start env_logger's message regex, which may contain commas.
            if let Some((name, value)) = directive.split_once('=') {
                if name.starts_with("mpv::") && name.contains('/') {
                    let level = value.split('/').next().unwrap_or_default().trim();
                    if let Ok(level) = level.parse::<LevelFilter>() {
                        builder.filter_module(name, level);
                        mpv_targets.push(name);
                        if let Some((_, regex)) = value.split_once('/') {
                            directives.push(format!("/{regex}"));
                            directives.extend(parts.map(str::to_owned));
                            break;
                        }
                        continue;
                    }
                }
            }
            let (name, suffix) = directive.split_at(directive.find(['=', '/']).unwrap_or(directive.len()));
            let name = if name == "soia::mpv" || name.starts_with("soia::mpv::") {
                name.replacen("soia::", "soia_lib::", 1)
            } else {
                name.to_owned()
            };
            if name.starts_with("soia") {
                soia_prefixes.push(name.clone());
            } else if name.starts_with("mpv::") {
                mpv_targets.push(directive.split(['=', '/']).next().unwrap());
            }
            directives.push(format!("{name}{suffix}"));
            if suffix.contains('/') {
                directives.extend(parts.map(str::to_owned));
                break;
            }
        }
        builder.parse_filters(&directives.join(","));
        for target in ["reqwest", "hyper", "hyper_util", "tauri_plugin_updater"] {
            builder.filter_module(target, LevelFilter::Warn);
        }
        let env = builder.build();
        // Subscribe at the highest requested native level, then filter each record.
        let mpv_level = Level::iter().filter(|&level| {
            mpv_targets.iter().any(|target| {
                env.enabled(&Metadata::builder().target(target).level(level).build())
            })
        }).last().map(|level| level.to_level_filter()).unwrap_or(LevelFilter::Off);
        soia_prefixes.sort_by_key(|name| std::cmp::Reverse(name.len()));
        Self { env, soia_prefixes, mpv_level }
    }

    pub(super) fn filter(&self) -> LevelFilter {
        self.env.filter()
    }

    // Use env_logger's longest-prefix rule across both namespaces. A raw
    // module directive must never turn into a directive for its entire group.
    fn target<'a>(&self, raw: &'a str) -> &'a str {
        let tag = source_tag(raw);
        if raw != tag {
            for name in &self.soia_prefixes {
                if raw.starts_with(name) {
                    return raw;
                }
                if tag.starts_with(name) {
                    return tag;
                }
            }
        }
        raw
    }

    pub(super) fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.env.enabled(&Metadata::builder()
            .target(self.target(metadata.target())).level(metadata.level()).build())
    }

    pub(super) fn matches(&self, record: &Record<'_>) -> bool {
        self.env.matches(&Record::builder().target(self.target(record.target()))
            .level(record.level()).args(*record.args()).build())
    }
}
