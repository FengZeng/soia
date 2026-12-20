use regex::Regex;
use std::borrow::Cow;
use std::sync::LazyLock;

// Match both full URLs and the request target in an HTTP trace. Strip the
// entire query or fragment, including parameters whose names we don't know.
static URL_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(/[^\s"<>?#]*)[?#][^\s"<>]*[^\s"'<>),\]]"#).unwrap()
});

// Keep the source and authority useful for diagnostics. The gateway and
// callback paths themselves are credentials, even in URLs with no query.
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?ix)
        (?P<scheme>://) [^/\s"?\#<>]* (?P<at>@)
      | (?P<route> /(?:stream|cast)/ | stream\.soia\.invalid/ ) [^\s"'<>;,\[\])]+
      | (?P<field>
            (?-u:\b)
            (?:
                (?:http-header-fields|cookies-file) ["']? [\x20\t]* [:=,]? [\x20\t]*
              | (?:
                    (?:proxy-)?authorization | (?:set-)?cookie | (?:x-)?api[-_]?key
                  | x-soia-remote-token | soia_remote_session | pair[-_]?code
                  | (?:soia[-_])?auth[-_](?:payload|signature(?:[-_]hex)?)
                  | (?:(?:access|auth|refresh|lease)[-_]?)?token | password | passwd
                ) (?:\\?["'])? [\x20\t]* [:=] [\x20\t]*
            )
        ) [^\r\n]+
    "#).unwrap()
});

pub(super) fn sanitize(message: &str) -> Cow<'_, str> {
    if !message.contains([':', '=', '/', '-']) {
        return Cow::Borrowed(message);
    }

    // Avoid allocating capture storage on ordinary playback messages.
    let message = if message.contains(['?', '#']) && URL_SUFFIX.is_match(message) {
        URL_SUFFIX.replace_all(message, "$1")
    } else {
        Cow::Borrowed(message)
    };
    if !SECRET.is_match(&message) {
        return message;
    }

    // Headers can contain multiple cookies or arbitrarily quoted mpv values.
    // Drop the rest of that line, but keep subsequent diagnostic lines.
    let masked = SECRET.replace_all(&message, "${scheme}${route}${field}[redacted]${at}");
    Cow::Owned(masked.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_playback_messages_are_borrowed() {
        for message in [
            "MPV Event Loop: MPV_EVENT_FILE_LOADED received.",
            "Stream #0:1 字幕 (中文) 1920x1080",
            "media gateway: fetch https://cdn.example/电影/file.mkv status=206",
            "https stream: registered Rust mpv stream callback protocol=soia-https",
        ] {
            assert!(matches!(sanitize(message), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn removes_credentials_and_url_suffixes_without_losing_context() {
        let message = "读取 'smb://用户:口令@[::1]:445/电影?sig=one&extra=two' https://host/#pair=123 status=403";
        assert_eq!(sanitize(message), "读取 'smb://[redacted]@[::1]:445/电影' https://host/ status=403");
        assert_eq!(sanitize("GET /path?url=private HTTP/1.1"), "GET /path HTTP/1.1");
        assert_eq!(sanitize("https://:pass@host?key=abc"), "https://[redacted]@host");
    }

    #[test]
    fn masks_gateway_cast_and_callback_tokens_even_in_mpv_commands() {
        let message = concat!(
            "loadfile edl://%28%http://127.0.0.1/stream/a1;",
            "!new_stream;%38%soia-https://stream.soia.invalid/b2",
        );
        let masked = sanitize(message);
        assert_eq!(masked, concat!(
            "loadfile edl://%28%http://127.0.0.1/stream/[redacted];",
            "!new_stream;%38%soia-https://stream.soia.invalid/[redacted]",
        ));
        assert_eq!(sanitize(&masked), masked);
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
            r#"{"password":"private"}"#,
            r#"Running command: set, args=[name="http-header-fields", value="X-Private: private"]"#,
        ] {
            assert!(!sanitize(message).contains("private"));
        }
        assert_eq!(sanitize("Cookie: a=1; b=2\r\nRange: bytes=0-"), "Cookie: [redacted]\r\nRange: bytes=0-");
    }
}
