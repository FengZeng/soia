//! Downstream HTTP request parsing and response framing for both listeners.
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_REQUEST_HEADER_BYTES: usize = 128 * 1024;

pub(super) enum RequestHeaderRead {
    Empty,
    Complete(Vec<u8>),
    TooLarge(Vec<u8>),
    Incomplete(Vec<u8>),
}

pub(super) async fn read_request_header(stream: &mut TcpStream) -> Result<RequestHeaderRead, String> {
    let mut bytes = Vec::with_capacity(16 * 1024);
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return if bytes.is_empty() {
                Ok(RequestHeaderRead::Empty)
            } else {
                Ok(RequestHeaderRead::Incomplete(bytes))
            };
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(end) = request_header_end(&bytes) {
            if end > MAX_REQUEST_HEADER_BYTES {
                return Ok(RequestHeaderRead::TooLarge(bytes));
            }
            bytes.truncate(end);
            return Ok(RequestHeaderRead::Complete(bytes));
        }
        if bytes.len() > MAX_REQUEST_HEADER_BYTES {
            return Ok(RequestHeaderRead::TooLarge(bytes));
        }
    }
}

fn request_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .or_else(|| {
            bytes.windows(2)
                .position(|window| window == b"\n\n")
                .map(|index| index + 2)
        })
}

pub(super) fn parse_request(request: &str) -> Result<(String, String, Option<String>), String> {
    let mut lines = request.lines();
    let request_line = lines.next().ok_or_else(|| "missing request line".to_string())?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or_default().to_string();
    let target = request_parts.next().unwrap_or_default().to_string();
    let range = lines.find_map(|line| {
        line.split_once(':').and_then(|(name, value)| {
            name.eq_ignore_ascii_case("range")
                .then(|| value.trim().to_string())
        })
    });
    Ok((method, target, range))
}

/// Both listeners must respect HEAD even when rejecting a partial request header.
pub(super) async fn read_media_request(
    stream: &mut TcpStream,
) -> Result<Option<(String, String, Option<String>)>, String> {
    let bytes = match read_request_header(stream).await? {
        RequestHeaderRead::Empty => return Ok(None),
        RequestHeaderRead::Complete(bytes) => bytes,
        RequestHeaderRead::TooLarge(bytes) => {
            let header = String::from_utf8_lossy(&bytes);
            let method = header.split_whitespace().next().unwrap_or_default();
            write_status(stream, method, 431, "Request Header Fields Too Large", b"request header too large").await?;
            return Ok(None);
        }
        RequestHeaderRead::Incomplete(bytes) => {
            let header = String::from_utf8_lossy(&bytes);
            let method = header.split_whitespace().next().unwrap_or_default();
            write_status(stream, method, 400, "Bad Request", b"incomplete request header").await?;
            return Ok(None);
        }
    };
    let (method, target, range) = parse_request(&String::from_utf8_lossy(&bytes))?;
    if method != "GET" && method != "HEAD" {
        write_status(stream, &method, 405, "Method Not Allowed", b"method not allowed").await?;
        return Ok(None);
    }
    Ok(Some((method, target, range)))
}

pub(super) async fn write_status(
    stream: &mut TcpStream,
    method: &str,
    code: u16,
    reason: &str,
    body: &[u8],
) -> Result<(), String> {
    write_response(
        stream,
        code,
        reason,
        "text/plain; charset=utf-8",
        Some(body.len() as u64),
        None,
        None,
    )
    .await?;
    if method == "HEAD" {
        return Ok(());
    }
    stream
        .write_all(body)
        .await
        .map_err(|error| error.to_string())
}

pub(super) async fn write_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    content_length: Option<u64>,
    content_range: Option<&str>,
    accept_ranges: Option<&str>,
) -> Result<(), String> {
    let mut header = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nConnection: close\r\n"
    );
    if let Some(length) = content_length {
        header.push_str(&format!("Content-Length: {length}\r\n"));
    }
    if let Some(range) = content_range {
        header.push_str(&format!("Content-Range: {range}\r\n"));
    }
    if let Some(accept_ranges) = accept_ranges {
        header.push_str(&format!("Accept-Ranges: {accept_ranges}\r\n"));
    }
    header.push_str("\r\n");
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::range::parse_content_range;

    #[test]
    fn request_parser_keeps_head_and_range_contract() {
        let request = "HEAD /stream/token HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=10-\r\n\r\n";
        assert_eq!(
            parse_request(request).unwrap(),
            ("HEAD".to_string(), "/stream/token".to_string(), Some("bytes=10-".to_string()))
        );
        assert_eq!(parse_content_range("bytes 10-99/100"), Some((10, 99, 100)));
    }
}
