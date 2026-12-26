fn terminal_error_text(detail: &str) -> String {
    let errors: Vec<_> = detail.lines().filter_map(|line| {
        let lower = line.to_ascii_lowercase();
        let index = lower.find("error:")?;
        if lower.find("warning:").is_some_and(|warning| warning < index) {
            return None;
        }
        Some(line[index + "error:".len()..].trim())
    }).collect();
    if errors.is_empty() { detail.to_string() } else { errors.join("\n") }
}

pub(super) fn is_cookie_read_error(detail: &str) -> bool {
    let text = terminal_error_text(detail).to_ascii_lowercase();
    text.lines().any(|line| {
        let cookie_read_failed = line.contains("cookie") && [
            "could not copy", "could not read", "could not find", "unable to get",
            "failed to decrypt", "database is locked",
        ].iter().any(|message| line.contains(message));
        let cookie_access_denied = [
            "cookie database", "cookies database", "cookies.sqlite", "/cookies", "\\cookies",
        ].iter().any(|path| line.contains(path)) && [
            "permission denied", "operation not permitted", "access denied", "cannot access",
        ].iter().any(|message| line.contains(message));
        cookie_read_failed || cookie_access_denied
            || (line.contains("failed to decrypt") && line.contains("dpapi"))
    })
}

pub(crate) fn format_failure_message(detail: &str) -> String {
    failure_diagnosis(detail).1.to_owned()
}

// Stable log categories and the corresponding user-facing explanations
// share the same classifier. Neither includes raw extractor output.
pub(super) fn failure_diagnosis(detail: &str) -> (&'static str, &'static str) {
    if let Some(code) = detail.strip_prefix("resolver:") {
        return match code {
            "disabled" => ("disabled", "Choose a video download tool (yt-dlp) in Settings."),
            "no_server" => ("no_server", "Select a YtResolver server in Settings."),
            "unauthorized" | "keyring" => ("unauthorized", "Check the YtResolver access token in Settings."),
            "identity" | "incompatible" => ("identity", "YtResolver identity or API changed. Check the server in Settings."),
            "source_forbidden" => ("source_forbidden", "YtResolver denied this device access."),
            "target_forbidden" => ("target_forbidden", "YtResolver only accepts public web pages."),
            "route_forbidden" => ("route_forbidden", "YtResolver has no usable default network route."),
            "engine_unavailable" => ("engine_unavailable", "YtResolver is preparing the extraction engine. Try again later."),
            "rate_limited" | "queue_full" | "upstream_rate_limited" => ("rate_limited", "Resolver or site is busy. Try again later."),
            "resolution_timeout" => ("timeout", "YtResolver timed out. Try again later."),
            "verification_required" => ("verification_required", "The site requires verification for anonymous playback. Try again later."),
            "login_required" => ("login_required", "The site requires sign-in. YtResolver only supports public media."),
            "unsupported_url" | "media_unavailable" => ("video_unavailable", "This page is unavailable for anonymous playback."),
            "format_unavailable" => ("format_unavailable", "No compatible media streams were found."),
            "pagination" | "empty_playlist" | "no_playlist" => ("playlist", "YtResolver could not read this playlist."),
            "unreachable" | "address" => ("unreachable", "Cannot reach YtResolver. Check the server address and LAN connection."),
            _ => ("resolver_failed", "YtResolver could not extract this page."),
        };
    }
    let text = terminal_error_text(detail).to_ascii_lowercase();
    if is_cookie_read_error(detail) {
        ("cookie_read_failed", "Browser cookies could not be read. Check Browser Cookies in Settings, then try again.")
    } else if text.contains("not a bot") || text.contains("sign in to confirm") {
        if text.contains("youtube") {
            ("verification_required", "YouTube requires sign-in verification. Configure Browser Cookies in Settings, then try again.")
        } else {
            ("verification_required", "This site requires sign-in verification. Configure Browser Cookies in Settings, then try again.")
        }
    } else if [
        "private video", "video is private", "video unavailable", "video is unavailable",
        "video has been removed", "video has been deleted", "video does not exist",
        "this video is not available", "not available in your country",
    ].iter().any(|message| text.contains(message)) {
        ("video_unavailable", "This video is private, removed, or unavailable to your account or region.")
    } else if [
        "sign in", "log in", "login required", "requires login", "authentication required",
        "http error 401",
    ].iter().any(|message| text.contains(message)) {
        ("login_required", "This page requires you to sign in. Configure Browser Cookies in Settings, then try again.")
    } else if text.contains("requested format is not available")
        || text.contains("no video formats found")
        || text.contains("no suitable formats")
    {
        ("format_unavailable", "The requested stream format is unavailable. Try Auto for Preferred Video Codec or a different Max Stream Resolution in Settings.")
    } else if text.contains("timed out") || text.contains("timeout") {
        ("timeout", "The webpage took too long to respond. Check your connection or proxy settings and try again.")
    } else if text.contains("unsupported url") {
        ("unsupported_url", "The webpage extractor does not support this URL.")
    } else if text.contains("yt-dlp is not configured") {
        ("not_configured", "yt-dlp was not found. Add it to PATH or select its executable in Settings > Video Download Tool (yt-dlp).")
    } else if text.contains("yt-dlp failed to start") {
        ("start_failed", "The video download tool could not be started. Check Video Download Tool (yt-dlp) in Settings.")
    } else {
        ("extraction_failed", "Unable to extract playable media from this page. Check access to the page and try again.")
    }
}

#[cfg(test)]
mod tests {
    use super::{format_failure_message, is_cookie_read_error};

    const BOT_CHALLENGE: &str = "WARNING: [youtube] No title found in player responses; falling back to title from initial data. Other metadata may also be missing\nERROR: [youtube] GdIFoLDQvDI: Sign in to confirm you’re not a bot. This helps protect our community. Use --cookies-from-browser or --cookies for the authentication. See https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp for how to manually pass cookies. Also see https://github.com/yt-dlp/yt-dlp/wiki/Extractors#exporting-youtube-cookies for tips on effectively exporting YouTube cookies";

    #[test]
    fn explains_the_complete_youtube_bot_challenge_using_app_settings() {
        assert_eq!(
            format_failure_message(BOT_CHALLENGE),
            "YouTube requires sign-in verification. Configure Browser Cookies in Settings, then try again.",
        );
        assert!(!is_cookie_read_error(BOT_CHALLENGE), "authentication advice is not a cookie read failure");
        assert!(!format_failure_message(BOT_CHALLENGE).contains("GdIFoLDQvDI"));
        assert!(!format_failure_message(BOT_CHALLENGE).contains("https://"));
    }

    #[test]
    fn unsupported_url_warnings_do_not_hide_real_authentication_failures() {
        let detail = format!("WARNING: [generic] Unsupported URL probe failed; trying another extractor\n{BOT_CHALLENGE}");
        assert_eq!(format_failure_message(&detail), format_failure_message(BOT_CHALLENGE));
        let detail = format!("ERROR: [generic] Unsupported URL: https://example.invalid/watch\n{BOT_CHALLENGE}");
        assert_eq!(format_failure_message(&detail), format_failure_message(BOT_CHALLENGE));
        assert_eq!(
            format_failure_message("ERROR: Unsupported URL: https://user:secret@example.invalid/watch?token=private"),
            "The webpage extractor does not support this URL.",
        );
    }

    #[test]
    fn diagnoses_cookie_access_without_treating_general_errors_as_cookie_errors() {
        for detail in [
            "ERROR: Could not copy Chrome cookie database. See the FAQ.",
            "ERROR: Could not find chromium cookies database in /Users/test/profile",
            "ERROR: Could not read cookies: Permission denied",
            "ERROR: Failed to decrypt with DPAPI",
        ] {
            assert!(is_cookie_read_error(detail), "{detail}");
            assert!(format_failure_message(detail).starts_with("Browser cookies could not be read."));
        }
        assert!(!is_cookie_read_error("ERROR: [youtube] HTTP Error 403: Forbidden. Use --cookies-from-browser for authentication"));
        assert!(!is_cookie_read_error("ERROR: [youtube] HTTP Error 403: Permission denied. Use --cookies-from-browser for authentication"));
        assert!(!is_cookie_read_error("ERROR: Unable to download webpage: Permission denied"));
    }

    #[test]
    fn keeps_specific_unavailability_format_and_timeout_diagnoses() {
        assert!(format_failure_message("ERROR: [youtube] Private video. Sign in if you've been granted access")
            .starts_with("This video is private"));
        assert!(format_failure_message("ERROR: [youtube] This video has been removed by the uploader")
            .starts_with("This video is private"));
        assert!(format_failure_message("WARNING: title unavailable\nERROR: Requested format is not available. Use --list-formats")
            .contains("Preferred Video Codec"));
        assert!(format_failure_message("yt-dlp timed out after 60s").contains("took too long"));
        assert!(format_failure_message("ERROR: Unable to download webpage: The read operation timed out")
            .contains("took too long"));
    }

    #[test]
    fn unknown_extractor_and_network_errors_remain_short_failures() {
        for detail in [
            "ERROR: Unknown extractor: ExampleExtractor",
            "ERROR: Unable to download webpage: HTTP Error 403: Forbidden",
            "yt-dlp returned invalid JSON: expected value at line 1 column 1",
        ] {
            assert_eq!(
                format_failure_message(detail),
                "Unable to extract playable media from this page. Check access to the page and try again.",
            );
        }
    }

    #[test]
    fn explains_missing_and_unusable_tool_configuration() {
        assert_eq!(
            format_failure_message("yt-dlp is not configured"),
            "yt-dlp was not found. Add it to PATH or select its executable in Settings > Video Download Tool (yt-dlp).",
        );
        assert!(format_failure_message("yt-dlp failed to start: No such file or directory")
            .contains("Video Download Tool (yt-dlp)"));
    }
}
