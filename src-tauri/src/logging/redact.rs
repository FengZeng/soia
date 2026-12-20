use regex::{Captures, Regex};
use std::borrow::Cow;
use std::sync::LazyLock;
use url::{Position, Url};

// Some IPTV and signed media links carry credentials in the path itself.
// Take the authority without userinfo, including non-HTTP hosts such as SMB.
pub(crate) fn safe_origin(raw: &str) -> String {
    let Ok(url) = Url::parse(raw) else { return "[redacted]".to_string() };
    if !url.has_host() {
        return "[redacted]".to_string();
    }
    format!("{}://{}", url.scheme(), &url[Position::BeforeHost..Position::AfterPort])
}

// Match network URLs embedded in commands and errors. Keep file paths, mpv
// pseudo-protocols and UDP listen addresses like udp://@:1234 intact.
static NETWORK_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?ix)
        (?:https?|soia-https|smb|(?:web)?davs?|wss?|rtmps?|rtsps?|srt|rist|mms[ht]?|s?ftps?|socks(?:[45]h?)?)
        :// [^\s"<>]+
    "#).unwrap()
});

static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?imx)
        (?P<scheme>://) [^/\s"?\#<>@]+ (?P<at>@)
      | (?P<route> (?:^|[\s"'=(\[]) /(?:stream|cast)/ | stream\.soia\.invalid/ ) [^\s"'<>;,\[\])]+
      | (?P<request> (?-u:\b)(?-i:GET|HEAD|POST|PUT|DELETE|PATCH|OPTIONS) [\x20\t]+ / ) [^\s"<>]+
      | (?P<field>
            (?-u:\b)
            (?:
                (?:location|referer) : [\x20\t]* //
              | (?:http-header-fields|cookies-file) ["']? [\x20\t]* , [\x20\t]* value=
              | (?:http-header-fields|cookies-file) [\x20\t]+
              | (?:
                    http-header-fields|cookies-file|(?:proxy-)?authorization|(?:set-)?cookie
                  | (?:x-)?api[-_]?key | x-soia-remote-token | soia_remote_session | pair[-_]?code
                  | (?:soia[-_])?auth[-_](?:payload|signature(?:[-_]hex)?)
                  | (?:(?:access|auth|refresh|lease)[-_]?)?token | password | passwd
                ) (?:\\?["'])? [\x20\t]* [:=] [\x20\t]*
            )
        ) [^\r\n]+
    "#).unwrap()
});

static HOME: LazyLock<Option<Regex>> = LazyLock::new(|| {
    home_pattern(std::env::home_dir()?.to_str()?)
});

fn home_pattern(home: &str) -> Option<Regex> {
    let home = home.trim_end_matches(['/', '\\']);
    if home.is_empty() || home.ends_with(':') {
        return None;
    }
    // A path printed with Debug can contain doubled Windows separators.
    let path = if home.contains('\\') {
        let parts = home.split('\\').map(regex::escape).collect::<Vec<_>>();
        format!("(?i:{})", parts.join(r"(?:\\{1,2}|/)"))
    } else {
        regex::escape(home)
    };
    Regex::new(&format!(r#"(?m)(^|[\s"'=:(\[]|file://){path}([/\\\s"'),\]:]|$)"#)).ok()
}

fn replace<'a>(message: Cow<'a, str>, pattern: &Regex, replacement: &str) -> Cow<'a, str> {
    // Avoid allocating capture storage on ordinary playback messages.
    if !pattern.is_match(&message) {
        return message;
    }
    Cow::Owned(pattern.replace_all(&message, replacement).into_owned())
}

pub(crate) fn sanitize(message: &str) -> Cow<'_, str> {
    if !message.contains([':', '=', '/', '\\', '-']) {
        return Cow::Borrowed(message);
    }
    let mut message = if message.contains("://") {
        NETWORK_URL.replace_all(message, |capture: &Captures<'_>| {
            let raw = &capture[0];
            let url = raw.trim_end_matches(['\'', ')', ',', ';', '.']);
            let mut origin = safe_origin(url);
            origin.push_str(&raw[url.len()..]);
            origin
        })
    } else {
        Cow::Borrowed(message)
    };
    // Headers can include several cookies or arbitrarily quoted mpv values.
    // Drop the rest of that line, but keep subsequent diagnostic lines.
    message = replace(message, &SECRET, "${scheme}${route}${request}${field}[redacted]${at}");
    if message.contains(['/', '\\']) {
        if let Some(pattern) = &*HOME {
            message = replace(message, pattern, "$1~$2");
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_playback_messages_are_borrowed() {
        for message in [
            "MPV Event Loop: MPV_EVENT_FILE_LOADED received.",
            "Stream #0:1 字幕 (中文) 1920x1080",
            "Opening '/Movies/Part#2/clip.mkv' failed",
            "Opening /Movies/stream/part?2.mp4",
            "Could not get /Movies/Part#2/clip.mkv",
            "Opening udp://@:1234",
            "Setting option 'http-header-fields' failed: bad header",
        ] {
            assert!(matches!(sanitize(message), Cow::Borrowed(_)), "{message}");
        }
    }

    #[test]
    fn network_addresses_only_retain_the_origin() {
        let message = "读取 'smb://用户:口令@[::1]:445/电影?sig=one&extra=two' https://host/#pair=123 status=403";
        assert_eq!(sanitize(message), "读取 'smb://[::1]:445' https://host status=403");
        assert_eq!(sanitize("https://:pass@host?key=abc"), "https://host");
        assert_eq!(sanitize("fetch https://tv.example/live/account/private/42.ts"), "fetch https://tv.example");
        assert_eq!(sanitize("srt://tv.example:1234?streamid=private"), "srt://tv.example:1234");
        assert_eq!(sanitize("GET /live/account/private/42.ts?key=abc HTTP/1.1"), "GET /[redacted] HTTP/1.1");
        assert_eq!(safe_origin("https://user:pass@tv.example:8443/live/private"), "https://tv.example:8443");
        assert_eq!(safe_origin("not a valid URL"), "[redacted]");
    }

    #[test]
    fn abbreviates_the_current_home_directory_at_path_boundaries() {
        let home = home_pattern("/Users/Test User").unwrap();
        let input = "from '/Users/Test User/Movies/Part#2' /Users/Test User2/file";
        assert_eq!(replace(Cow::Borrowed(input), &home, "$1~$2"), "from '~/Movies/Part#2' /Users/Test User2/file");
        let windows = home_pattern(r"C:\Users\Test").unwrap();
        for (input, expected) in [
            (r"C:\Users\Test\Videos", r"~\Videos"),
            (r"C:\\Users\\Test\\Videos", r"~\\Videos"),
            ("c:/Users/Test/Videos", "~/Videos"),
        ] {
            assert_eq!(replace(Cow::Borrowed(input), &windows, "$1~$2"), expected);
        }
        assert!(home_pattern("/").is_none());
    }

    #[test]
    fn masks_gateway_cast_and_callback_tokens_even_in_mpv_commands() {
        let message = concat!(
            "loadfile edl://%28%http://127.0.0.1/stream/a1;",
            "!new_stream;%38%soia-https://stream.soia.invalid/b2",
        );
        let masked = sanitize(message);
        assert!(!masked.contains("a1") && !masked.contains("b2"));
        assert_eq!(sanitize(&masked), masked);
        assert_eq!(sanitize("soia-https://stream.soia.invalid/b2"), "soia-https://stream.soia.invalid");
        assert_eq!(sanitize("stream.soia.invalid/b2"), "stream.soia.invalid/[redacted]");
        assert_eq!(
            sanitize("/cast/private/media /cast/lease/resource/child"),
            "/cast/[redacted] /cast/[redacted]"
        );
    }

    #[test]
    fn redacts_sensitive_headers_options_and_remote_sessions() {
        for message in [
            "Proxy-Authorization: Basic private",
            "aUtHoRiZaTiOn: Bearer private",
            "Cookie: sid=abc; other=private",
            "Set-Cookie: private; HttpOnly",
            "X-Soia-Remote-Token: private",
            "X-Api-Key: private",
            "soia_remote_session=private",
            "SOIA_AUTH_SIGNATURE_HEX=private",
            "--http-header-fields X-Custom: private",
            "--cookies-file private",
            "Location: //user:private@host/file",
            r#"{"password":"private"}"#,
            r#"Running command: set, args=[name="http-header-fields", value="X-Private: private"]"#,
            "Setting option 'http-header-fields' = 'X-Private: private'",
        ] {
            assert!(!sanitize(message).contains("private"));
        }
        assert_eq!(sanitize("Cookie: a=1; b=2\r\nRange: bytes=0-"), "Cookie: [redacted]\r\nRange: bytes=0-");
    }
}
