use bytes::Bytes;
use http::StatusCode;
use serde_json::{Value, json};
use std::error::Error;

pub const SSE_HEARTBEAT_FRAME: &[u8] = b": heartbeat\n\n";
pub const MAX_PENDING_WHITESPACE_BYTES: usize = 1024;

// Lifecycle and terminal events can include the complete set of tool schemas.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub fn format_error_chain(err: &dyn Error) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(source) = current {
        out.push_str(": ");
        out.push_str(&source.to_string());
        current = source.source();
    }
    out
}

#[derive(Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
}

pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

impl SseDecoder {
    /// Consume through one data event, leaving the rest of the chunk to the caller.
    /// Comments and empty frames never count as downstream activity.
    pub fn next(&mut self, chunk: &mut &[u8]) -> Result<Option<SseEvent>, &'static str> {
        while !chunk.is_empty() {
            let len = chunk
                .iter()
                .position(|&b| b == b'\n')
                .map_or(chunk.len(), |i| i + 1);
            if len > MAX_FRAME_BYTES - self.buf.len() {
                return Err("Responses SSE frame exceeds 16 MiB");
            }
            self.buf.extend_from_slice(&chunk[..len]);
            *chunk = &chunk[len..];
            if !(self.buf.ends_with(b"\n\n")
                || self.buf.ends_with(b"\n\r\n")
                || self.buf == b"\n"
                || self.buf == b"\r\n")
            {
                continue;
            }
            let text =
                std::str::from_utf8(&self.buf).map_err(|_| "Invalid UTF-8 in Responses SSE")?;
            let mut event = None;
            let mut data = String::new();
            for line in text.lines() {
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => event = Some(value.to_owned()),
                    "data" => {
                        data.push_str(value);
                        data.push('\n');
                    }
                    _ => {}
                }
            }
            self.buf.clear();
            if data.pop().is_some() {
                return Ok(Some(SseEvent { event, data }));
            }
        }
        Ok(None)
    }
}

pub fn responses_error(value: &Value) -> (u16, &str) {
    let err = value
        .pointer("/response/error")
        .or_else(|| value.get("error"))
        .unwrap_or(value);
    let code = match err["code"].as_str() {
        Some("gateway_stream_timeout") => 504,
        Some("gateway_stream_terminated") => 502,
        _ => numeric_status(&err["code"]).unwrap_or_else(|| match err["type"].as_str() {
            Some("rate_limit_error") => 429,
            Some("invalid_request_error") => 400,
            Some("authentication_error") => 401,
            Some("permission_error") => 403,
            Some("not_found_error") => 404,
            _ => 502,
        }),
    };
    (
        code,
        err["message"]
            .as_str()
            .unwrap_or("Upstream Responses error"),
    )
}

fn agy_error_payload(status: u16, message: &str) -> Value {
    let grpc_status = match status {
        400 | 422 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        408 | 504 => "DEADLINE_EXCEEDED",
        429 => "RESOURCE_EXHAUSTED",
        502 | 503 => "UNAVAILABLE",
        _ => "INTERNAL",
    };
    json!({
        "error": {
            "code": status,
            "message": message,
            "status": grpc_status,
        }
    })
}

/// JSON error body for non-streaming or pre-commit HTTP error responses.
pub fn agy_error_json(status: u16, message: &str) -> Bytes {
    Bytes::from(agy_error_payload(status, message).to_string())
}

/// Format an in-band SSE error frame in Antigravity's native wire format:
/// raw unframed JSON (no `data:` prefix) terminated by `\n\n` with a numeric
/// `error.code`. Antigravity's SSE parser treats `data: {"error": ...}` as an
/// empty completion, whereas raw JSON triggers native HTTP error handling
/// (with backoff retry on 408/429/502/503/504 and surfaced errors on 4xx/500).
pub fn agy_sse_error_frame(status: u16, message: &str) -> Bytes {
    Bytes::from(format!("{}\n\n", agy_error_payload(status, message)))
}

pub fn extract_upstream_error_message(status: StatusCode, body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("Upstream request failed with HTTP {}", status.as_u16()))
}

fn numeric_status(code: &Value) -> Option<u16> {
    let n = code.as_u64().or_else(|| code.as_str()?.parse().ok())?;
    (400..=599).contains(&n).then_some(n as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_handles_mixed_endings_comments_and_multiline_data_at_every_split() {
        let wire = ": hello\r\n\nevent: answer\r\ndata:  Café\ndata:🌱\n\r\n".as_bytes();
        for split in 0..=wire.len() {
            let mut decoder = SseDecoder::default();
            let mut events = Vec::new();
            for mut chunk in [&wire[..split], &wire[split..]] {
                while let Some(frame) = decoder.next(&mut chunk).unwrap() {
                    events.push(frame);
                }
            }
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event.as_deref(), Some("answer"));
            assert_eq!(events[0].data, " Café\n🌱");
        }
    }

    #[test]
    fn decoder_bounds_unterminated_frames_and_rejects_invalid_utf8() {
        let mut decoder = SseDecoder::default();
        assert!(decoder.next(&mut &b"data: \xff\n\n"[..]).is_err());
        let mut decoder = SseDecoder::default();
        let block = vec![b'x'; 64 * 1024];
        for _ in 0..MAX_FRAME_BYTES / block.len() {
            assert!(decoder.next(&mut &block[..]).unwrap().is_none());
        }
        assert!(decoder.next(&mut &b"x"[..]).is_err());
    }

    #[test]
    fn distinguishes_http_json_error_from_inband_sse_error_frame() {
        let http_body = agy_error_json(429, "Overloaded");
        assert!(!http_body.ends_with(b"\n\n"));
        let sse_frame = agy_sse_error_frame(429, "Overloaded");
        assert!(sse_frame.ends_with(b"\n\n"));
        assert!(!sse_frame.starts_with(b"data:"));
        let parsed: Value = serde_json::from_slice(&http_body).unwrap();
        assert_eq!(parsed, serde_json::from_slice::<Value>(&sse_frame).unwrap());
        assert_eq!(parsed["error"]["code"], 429);
        assert_eq!(parsed["error"]["status"], "RESOURCE_EXHAUSTED");
        assert_eq!(parsed["error"]["message"], "Overloaded");
    }

    #[test]
    fn formats_nested_error_source_chain() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("request failed")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let err = Outer(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ));
        assert_eq!(format_error_chain(&err), "request failed: connection reset");
    }
}
