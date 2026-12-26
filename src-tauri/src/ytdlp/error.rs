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

fn youtube_js_failure(text: &str) -> bool {
    text.lines().any(|line| line.contains("[youtube]") && [
        "n challenge solving failed", "signature solving failed",
        "no supported javascript runtime could be found",
    ].iter().any(|message| line.contains(message)))
}

fn mentions_cookie_database(line: &str) -> bool {
    line.contains("cookie database") || line.contains("cookies database")
        || (!line.contains("://") && ["cookies.sqlite", "/cookies", "\\cookies"]
            .iter().any(|target| line.contains(target)))
}

fn cookie_access_denied(line: &str) -> bool {
    !line.contains("http error")
        && (mentions_cookie_database(line) || (line.contains("could not read") && line.contains(" cookies")))
        && ["permission denied", "operation not permitted", "access denied"]
            .iter().any(|message| line.contains(message))
}

fn cookie_read_failed(line: &str) -> bool {
    cookie_access_denied(line)
        || (line.contains("cannot access") && mentions_cookie_database(line))
        || (line.contains("cookie") && [
            "could not copy", "could not read", "could not find", "unable to get",
            "failed to decrypt", "database is locked",
        ].iter().any(|message| line.contains(message)))
        || (line.contains("failed to decrypt") && line.contains("dpapi"))
}

pub(super) fn is_cookie_read_error(detail: &str) -> bool {
    terminal_error_text(detail).to_ascii_lowercase().lines().any(cookie_read_failed)
}

#[cfg(target_os = "macos")]
const COOKIE_PERMISSION_DENIED: &str = "cookie_permission_denied";

// yt-dlp's directory walk can silently skip a protected browser folder and
// report a missing database. Only open the selected browser's known directory.
#[cfg(target_os = "macos")]
pub(super) fn diagnose_cookie_directory(
    browser: &str, detail: String, open_dir: impl FnOnce(&std::path::Path) -> std::io::Result<()>,
) -> String {
    let directory = match browser {
        "chrome" => "Google/Chrome",
        "firefox" => "Firefox/Profiles",
        "edge" => "Microsoft Edge",
        "opera" => "com.operasoftware.Opera",
        _ => return detail,
    };
    let missing = format!("could not find {browser} cookies database in ");
    if !terminal_error_text(&detail).to_ascii_lowercase().lines().any(|line| line.starts_with(&missing)) {
        return detail;
    }
    let Some(home) = std::env::home_dir() else { return detail };
    let path = home.join("Library/Application Support").join(directory);
    if open_dir(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
        return format!("{COOKIE_PERMISSION_DENIED}\n{detail}");
    }
    detail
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
    let format_unavailable = text.contains("requested format is not available")
        || text.contains("no video formats found")
        || text.contains("no suitable formats");
    // yt-dlp can report the challenge failure only as a warning before a
    // generic format error. Other terminal errors keep their diagnosis.
    let js_failure = youtube_js_failure(&text)
        || (format_unavailable && youtube_js_failure(&detail.to_ascii_lowercase()));
    #[cfg(target_os = "macos")]
    if detail.lines().next() == Some(COOKIE_PERMISSION_DENIED) || text.lines().any(cookie_access_denied) {
        return (COOKIE_PERMISSION_DENIED, "macOS blocked access to browser cookies. In System Settings > Privacy & Security > Files & Folders, expand Soia and turn on the switch for your browser.");
    }
    if text.lines().any(cookie_read_failed) {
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
    } else if js_failure {
        ("js_challenge_failed", "YouTube's JavaScript challenge failed. Check that yt-dlp can run Deno and that yt-dlp and yt-dlp-ejs are up to date.")
    } else if format_unavailable {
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
            "ERROR: Failed to decrypt with DPAPI",
        ] {
            assert!(is_cookie_read_error(detail), "{detail}");
            assert!(format_failure_message(detail).starts_with("Browser cookies could not be read."));
        }
        assert!(!is_cookie_read_error("ERROR: [youtube] HTTP Error 403: Forbidden. Use --cookies-from-browser for authentication"));
        assert!(!is_cookie_read_error("ERROR: [youtube] HTTP Error 403: Permission denied. Use --cookies-from-browser for authentication"));
        assert!(!is_cookie_read_error("ERROR: HTTP Error 403: Access denied. See https://example.invalid/cookies"));
        assert!(!is_cookie_read_error("ERROR: Access denied: https://example.invalid/cookies"));
        assert!(!is_cookie_read_error("ERROR: Unable to download webpage: Permission denied"));
    }

    #[test]
    fn only_cookie_access_denials_get_macos_permission_guidance() {
        for detail in [
            "ERROR: Could not read browser cookies: Permission denied",
            "ERROR: Could not read cookies: Permission denied",
            "ERROR: [Errno 1] Operation not permitted: '/Users/private/Profile 1/Cookies'",
            "ERROR: Access denied: /Users/private/firefox/cookies.sqlite",
        ] {
            assert!(is_cookie_read_error(detail));
            let (reason, message) = super::failure_diagnosis(detail);
            if cfg!(target_os = "macos") {
                assert_eq!(reason, "cookie_permission_denied");
                assert!(message.contains("System Settings > Privacy & Security > Files & Folders"));
                assert!(message.contains("expand Soia and turn on the switch for your browser"));
                assert!(!message.contains("terminal"));
            } else {
                assert_eq!(reason, "cookie_read_failed");
                assert!(!message.contains("macOS"));
            }
            assert!(!message.contains("/Users/"));
        }
        for detail in [
            "ERROR: Could not copy Chrome cookie database",
            "ERROR: Could not read cookies: database is locked",
            "ERROR: Failed to decrypt cookies",
            "ERROR: Could not read cookies\nERROR: Unable to download webpage: Permission denied",
        ] {
            assert_eq!(super::failure_diagnosis(detail).0, "cookie_read_failed");
        }
        let warning = format!("WARNING: Permission denied: /private/Cookies\n{BOT_CHALLENGE}");
        assert_eq!(super::failure_diagnosis(&warning).0, "verification_required");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_database_needs_a_denied_browser_directory_before_suggesting_permissions() {
        use std::io::ErrorKind;
        for (browser, directory) in [
            ("chrome", "Google/Chrome"), ("firefox", "Firefox/Profiles"),
            ("edge", "Microsoft Edge"), ("opera", "com.operasoftware.Opera"),
        ] {
            let detail = format!("yt-dlp exited with status exit status: 1: ERROR: could not find {browser} cookies database in \"/private/untrusted\"");
            let denied = super::diagnose_cookie_directory(browser, detail.clone(), |path| {
                assert_eq!(path, std::env::home_dir().unwrap().join("Library/Application Support").join(directory));
                Err(ErrorKind::PermissionDenied.into())
            });
            let combined = format!("{denied}\n{BOT_CHALLENGE}");
            let (reason, message) = super::failure_diagnosis(&combined);
            assert_eq!(reason, "cookie_permission_denied");
            assert!(!message.contains("untrusted"));
            assert!(combined.contains(&detail));
            for result in [Ok(()), Err(ErrorKind::NotFound.into()), Err(ErrorKind::Other.into())] {
                let error = super::diagnose_cookie_directory(browser, detail.clone(), |_| result);
                assert_eq!(super::failure_diagnosis(&error).0, "cookie_read_failed");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_checks_the_selected_browser_on_a_matching_missing_database_error() {
        for (browser, detail) in [
            ("chrome", "ERROR: Failed to decrypt cookies"),
            ("chrome", "ERROR: could not find firefox cookies database in /private"),
            ("chrome:other", "ERROR: could not find chrome cookies database in /private"),
            ("chrome", BOT_CHALLENGE),
        ] {
            let error = super::diagnose_cookie_directory(browser, detail.to_owned(), |_| panic!("unexpected probe"));
            assert_eq!(error, detail);
        }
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
    fn youtube_js_warnings_explain_missing_formats_without_exposing_extractor_details() {
        let detail = "yt-dlp exited with status exit status: 1: WARNING: [youtube] private-id: n challenge solving failed: Some (or all) formats may be missing. See https://example.invalid/private\n\
            WARNING: Only images are available for download. use --list-formats to see them\n\
            ERROR: [youtube] private-id: Requested format is not available. Use --list-formats for a list of available formats";
        let (reason, message) = super::failure_diagnosis(detail);
        assert_eq!(reason, "js_challenge_failed");
        assert!(message.contains("Deno") && message.contains("yt-dlp-ejs"));
        for unwanted in ["Preferred Video Codec", "Max Stream Resolution", "private-id", "https://"] {
            assert!(!message.contains(unwanted));
        }
        for detail in [
            "WARNING: [youtube] Signature solving failed\nERROR: No video formats found",
            "WARNING: [youtube] No supported JavaScript runtime could be found\nERROR: No suitable formats",
            "ERROR: [youtube] n challenge solving failed",
        ] {
            assert_eq!(super::failure_diagnosis(detail).0, reason);
        }
    }

    #[test]
    fn youtube_js_warnings_do_not_override_unrelated_errors() {
        for (detail, expected) in [
            (BOT_CHALLENGE, "verification_required"),
            ("ERROR: Could not read cookies: database is locked", "cookie_read_failed"),
            ("ERROR: [youtube] Private video", "video_unavailable"),
            ("ERROR: Unable to download webpage: timed out", "timeout"),
        ] {
            let combined = format!("WARNING: [youtube] n challenge solving failed\n{detail}");
            assert_eq!(super::failure_diagnosis(&combined).0, expected);
        }
        for warning in ["Only images are available for download", "[generic] Signature solving failed"] {
            let detail = format!("WARNING: {warning}\nERROR: Requested format is not available");
            assert_eq!(super::failure_diagnosis(&detail).0, "format_unavailable");
        }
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
