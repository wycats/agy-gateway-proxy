use crate::config::parse_loopback_http;
use serde::Deserialize;
use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    thread,
    time::Duration,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthStatus {
    pub ok: bool,
    pub upstream: String,
    pub catalog_source: String,
    pub model_count: usize,
    pub fetched_at_unix_secs: Option<u64>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub unmatched_seats: Vec<String>,
    #[serde(default)]
    pub dropped_seats: Vec<String>,
}

pub fn fetch_health(gateway_url: &str, timeout: Duration) -> Result<HealthStatus, String> {
    let (host, port, base_path) = parse_loopback_http(gateway_url)
        .ok_or_else(|| format!("cannot probe non-loopback or non-HTTP URL: {gateway_url}"))?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("failed resolving {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("no address resolved for {host}:{port}"))?;

    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("connect {addr} failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let path = format!("{base_path}/health");
    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write /health request failed: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read /health response failed: {e}"))?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from /health".to_string())?;
    let header_text = std::str::from_utf8(&raw[..split])
        .map_err(|_| "non-UTF-8 HTTP headers from /health".to_string())?;
    let status_line = header_text.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status_code != 200 {
        return Err(format!("/health returned HTTP {status_code}"));
    }

    let is_chunked = header_text.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let body_bytes = &raw[split + 4..];
    let decoded = if is_chunked {
        decode_chunked(body_bytes)?
    } else {
        body_bytes.to_vec()
    };

    serde_json::from_slice(&decoded).map_err(|e| format!("invalid /health JSON: {e}"))
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = input
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked /health body".to_string())?;
        let size_str = std::str::from_utf8(&input[..line_end])
            .map_err(|_| "non-UTF-8 chunk size".to_string())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| format!("invalid chunk size: {size_str}"))?;
        input = &input[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if input.len() < size + 2 {
            return Err("truncated chunked /health body".to_string());
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
}

pub fn wait_for_health(
    gateway_url: &str,
    attempts: usize,
    interval: Duration,
) -> Result<HealthStatus, String> {
    let mut last_err = String::from("no health check attempts made");
    for attempt in 0..attempts {
        match fetch_health(gateway_url, Duration::from_secs(1)) {
            Ok(status) if status.ok => return Ok(status),
            Ok(_) => last_err = "/health reported ok=false".to_string(),
            Err(err) => last_err = err,
        }
        if attempt + 1 < attempts {
            thread::sleep(interval);
        }
    }
    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn fetches_plain_and_chunked_health_json() {
        let payload = r#"{"ok":true,"upstream":"https://example.test","catalogSource":"gateway","modelCount":31,"fetchedAtUnixSecs":123,"lastError":null,"unmatchedSeats":[],"droppedSeats":[]}"#;

        for chunked in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf);
                if chunked {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{payload}\r\n0\r\n\r\n",
                        payload.len()
                    );
                    sock.write_all(resp.as_bytes()).unwrap();
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    sock.write_all(resp.as_bytes()).unwrap();
                }
            });

            let url = format!("http://{addr}");
            let status = fetch_health(&url, Duration::from_secs(2)).unwrap();
            assert!(status.ok);
            assert_eq!(status.catalog_source, "gateway");
            assert_eq!(status.model_count, 31);
            handle.join().unwrap();
        }
    }
}
