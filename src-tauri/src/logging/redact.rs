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
        (?:https?|soia-https|smb|(?:web)?davs?|wss?|rtmpt?[es]?|rtsps?|srt|rist|mms[ht]?|s?ftps?|socks(?:[45]h?)?)
        :// [^\s"<>]+
    "#).unwrap()
});

// FFmpeg can also open schemes outside the list above. Strip their query
// and fragment after processing nested URLs (e.g. edl://...https://...).
// Require an authority so local paths such as file:///Movies/A#2 survive.
static URL_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?ix)
        ( [a-z][a-z0-9+.-]* :// [^/\s"<>?\#] [^\s"<>?\#]* )
        [?\#] [^\s"<>]* [^\s"<>'),.;:\]]
    "#).unwrap()
});

static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?imx)
        (?P<scheme>://) [^/\s"?\#<>@]+ (?P<at>@)
      | (?P<route> (?:^|[\s"'=(\[]) /(?:stream|cast)/ | stream\.soia\.invalid/ ) [^\s"'<>;,\[\])]+
      | (?P<request> (?-u:\b)(?-i:GET|HEAD|POST|PUT|DELETE|PATCH|OPTIONS) [\x20\t]+ /? ) [^\s"<>]+
      | (?P<target>
            (?-u:\b)
            (?:
                (?:request|requested[\x20\t]+resource|http[\x20\t]+error) [\x20\t]* [:=] [\x20\t]*
              | (?:
                    request|redirecting[\x20\t]+to|(?-x:http error [0-9]{3}:?)
                  | (?-x:HLS request for url|keepalive request failed for|Error when loading first segment)
                ) [\x20\t]+
            ) ["']?
        ) [^\s"'<>]* [/?\#] [^\s"'<>]*
      # Match the whole relative URL before a token field can eat trailing diagnostics.
      # Accept flags and array keys, but leave filenames like Part#2/clip.mkv alone.
      | (?P<relative> ^|[\s"'=(\[] )
        (?:
            // [^/\s"'<>]
          | [^\s"'<>?\#=]* [?\#] [^/\s"'<>?\#=]+ =
        ) [^\s"'<>]*
      | (?P<field>
            (?-u:\b)
            (?:
                (?:location|referer) : [\x20\t]*
              | (?:http-header-fields(?:-[a-z]+)?|cookies-file)
                (?: (?:\\?["'])? [\x20\t]* [:=,] [\x20\t]* | [\x20\t]+ )
              | (?:
                    (?:proxy-)?authorization|(?:set-)?cookie|x-sessioncookie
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
            let url = raw.trim_end_matches(['\'', ')', ',', ';', '.', ':']);
            let mut origin = safe_origin(url);
            origin.push_str(&raw[url.len()..]);
            origin
        })
    } else {
        Cow::Borrowed(message)
    };
    if message.contains("://") && message.contains(['?', '#']) {
        message = replace(message, &URL_SUFFIX, "$1");
    }
    // Headers can include several cookies or arbitrarily quoted mpv values.
    // Drop the rest of that line, but keep subsequent diagnostic lines.
    message = replace(message, &SECRET, "${scheme}${route}${request}${target}${relative}${field}[redacted]${at}");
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
            "Opening file:///Movies/Part#2/clip?3.mkv",
            "Opening '/Movies/Part#2/file=name.mkv' for reading",
            "Opening 'C:\\Movies\\Part#2\\clip.mkv' failed",
            "Could not get /Movies/Part#2/clip.mkv",
            "HTTP error 403 Forbidden",
            "HLS request failed after 2 retries",
            "Opening udp://@:1234",
            "Setting option 'http-header-fields' failed: bad header",
        ] {
            assert!(matches!(sanitize(message), Cow::Borrowed(_)), "{message}");
        }
    }

    #[test]
    fn protects_signed_segments_and_scheme_relative_urls() {
        for target in [
            "part.ts?download&X-Amz-Signature=private",
            "part.ts?download&token=private",
            "../sub/seg.ts?flag&debug&sig[]=private",
            "segment?auth[0]=private",
            "part.ts?sig%5Bkey%5D=private",
            "//user:private@host:8080/segment.ts",
            "//host/live/user/private/42.ts",
            "//[::1]:8443/live/private",
        ] {
            let masked = sanitize(&format!("Opening '{target}' for reading")).into_owned();
            assert_eq!(masked, "Opening '[redacted]' for reading", "{target}");
            assert_eq!(sanitize(&masked), masked);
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
        assert_eq!(sanitize("failed https://host/item?sig=private: retrying"), "failed https://host: retrying");
        assert_eq!(safe_origin("https://user:pass@tv.example:8443/live/private"), "https://tv.example:8443");
        assert_eq!(safe_origin("not a valid URL"), "[redacted]");
    }

    #[test]
    fn redacts_ffmpeg_relative_headers_and_request_targets() {
        for message in [
            "ffmpeg/http: header='Location: /live/media?sig=private'",
            "header='Location: ../media?X-Amz-Signature=private'",
            "Location: ?sig=private",
            "location: segment.ts?key=private",
            "Referer: /live/user/private/42.ts",
            "Referer: ../playlist#private",
            "Referer: ?sig=private",
            "Referer: media?key=private",
            "request: GET /live/media?sig=private HTTP/1.1",
            "request: HEAD ../live/media?sig=private HTTP/1.1",
            "Request: /live/media?sig=private",
            "Request: segment.ts?sig=private",
            "Request /live/media?sig=private",
            "ffmpeg: HTTP error: /page?auth=private",
            "HTTP error 403 /live/user/private/42.ts",
            "Requested resource: /live/user/private/42.ts",
            "HLS request for url '../user/private/42.ts', offset 0, playlist 1",
            "keepalive request failed for '/live/user/private/42.ts' with error: 'EOF'",
            "Error when loading first segment '../live/user/private/42.ts'",
            "Status 302: Redirecting to ../segment.ts?sig=private",
            "Opening '/live/user/private/42.ts?sig=private' for reading",
            "hls: Error when loading first segment 'segment.ts?sig=private'",
            "path=../movie?X-Amz-Signature=private",
        ] {
            let masked = sanitize(message);
            assert!(!masked.contains("private"), "{message}");
            assert_eq!(sanitize(&masked), masked);
        }
        assert_eq!(
            sanitize("Location: /video?sig=private\r\nRange: bytes=0-"),
            "Location: [redacted]\r\nRange: bytes=0-"
        );
        assert_eq!(
            sanitize("HLS request for url '../live/user/private', offset 32, playlist 1"),
            "HLS request for url '[redacted]', offset 32, playlist 1"
        );
    }

    #[test]
    fn rtmp_variants_hide_stream_keys_in_the_path() {
        for scheme in ["rtmp", "rtmps", "rtmpt", "rtmpts", "rtmpe", "rtmpte"] {
            let message = format!("retry {scheme}://host/live/private?auth=private#extra: timeout");
            let masked = sanitize(&message);
            assert_eq!(masked, format!("retry {scheme}://host: timeout"));
            assert_eq!(sanitize(&masked), masked);
        }
    }

    #[test]
    fn strips_unknown_scheme_queries_and_fragments_without_losing_diagnostics() {
        for (message, expected) in [
            ("srtp://host:443?srtp_in_params=private", "srtp://host:443"),
            ("Open 'custom+tcp://host/item#private' failed", "Open 'custom+tcp://host/item' failed"),
            ("retry custom://host/item?auth=private#extra: timeout", "retry custom://host/item: timeout"),
            ("udp://@:1234?key=private", "udp://@:1234"),
        ] {
            let masked = sanitize(message);
            assert_eq!(masked, expected);
            assert_eq!(sanitize(&masked), masked);
        }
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
            "x-sessioncookie: private",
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
            r#"Run command: change-list, flags=0, args=[name="http-header-fields", operation="append", value="X-Access: private"]"#,
            "Setting option 'http-header-fields' = 'X-Private: private'",
            "Setting option 'http-header-fields-append' = 'X-Session-Id: private' (flags = 4)",
            "Setting option 'http-header-fields-add' = 'X-Playback-Auth: private' (flags = 4)",
        ] {
            let masked = sanitize(message);
            assert!(!masked.contains("private"), "{message}");
            assert_eq!(sanitize(&masked), masked);
        }
        assert_eq!(sanitize("Cookie: a=1; b=2\r\nRange: bytes=0-"), "Cookie: [redacted]\r\nRange: bytes=0-");
    }
}
