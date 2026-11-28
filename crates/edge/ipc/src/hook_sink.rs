//! Ultra-fast synchronous loopback HTTP/1.1 hook delivery (`hrn hook-sink`).
//!
//! Runs completely without Tokio so native CLI hooks (`claude`, `codex`, `agy`, `hrn`) complete
//! in ~5–15 ms on Windows and never block or stall a coding agent turn.

use crate::mux_protocol::HookIngestBody;
use hrn_kernel::{HrnError, Result};
use std::io::{IsTerminal, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Maximum hook stdin payload read (2 MiB).
const MAX_HOOK_STDIN_BYTES: usize = 2 * 1024 * 1024;
/// Connect / read / write timeout for loopback hook delivery.
const HOOK_IO_TIMEOUT: Duration = Duration::from_secs(2);

struct LoopbackEndpoint {
    addr: SocketAddr,
    host_header: String,
    path: String,
}

fn parse_loopback_http_url(url: &str) -> Result<LoopbackEndpoint> {
    if url.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(HrnError::Config(
            "hook URL contains invalid control characters".to_owned(),
        ));
    }
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| HrnError::Config(format!("hook URL must use `http://`: `{url}`")))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (
            rest.get(..idx).unwrap_or(rest),
            rest.get(idx..).unwrap_or("/"),
        ),
        None => (rest, "/"),
    };
    let (host, port_str) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (h, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| HrnError::Config(format!("malformed IPv6 host in `{url}`")))?;
        let p = tail
            .strip_prefix(':')
            .ok_or_else(|| HrnError::Config(format!("missing port in `{url}`")))?;
        (h, p)
    } else {
        authority
            .split_once(':')
            .ok_or_else(|| HrnError::Config(format!("missing port in `{url}`")))?
    };
    let is_loopback =
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
    if !is_loopback {
        return Err(HrnError::Auth(format!(
            "refusing non-loopback hook sink host `{host}`"
        )));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| HrnError::Config(format!("invalid port `{port_str}` in `{url}`")))?;
    let resolved = (host, port)
        .to_socket_addrs()
        .map_err(|e| HrnError::Io(format!("resolve loopback hook host `{host}`: {e}")))?
        .find(|sa| sa.ip().is_loopback())
        .ok_or_else(|| HrnError::Auth(format!("hook host `{host}` did not resolve to loopback")))?;
    Ok(LoopbackEndpoint {
        addr: resolved,
        host_header: authority.to_owned(),
        path: path.to_owned(),
    })
}

/// Read hook payload bytes from stdin (bounded by 2 MiB) and parse as JSON (falling back to
/// `{"raw": "..."}` for non-JSON stdin or `{}` when stdin is empty / a TTY).
#[must_use]
pub fn read_hook_stdin_json() -> serde_json::Value {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return serde_json::json!({});
    }
    let mut raw = Vec::new();
    let _ = stdin
        .take(MAX_HOOK_STDIN_BYTES as u64)
        .read_to_end(&mut raw);
    parse_hook_payload(&raw)
}

/// Parse raw stdin bytes into a JSON [`serde_json::Value`] without failing on plain text.
#[must_use]
pub fn parse_hook_payload(raw: &[u8]) -> serde_json::Value {
    let trimmed = std::str::from_utf8(raw).map_or("", str::trim);
    if trimmed.is_empty() {
        return serde_json::json!({});
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| serde_json::json!({ "raw": trimmed }))
}

/// Synchronously POST a [`HookIngestBody`] to a strictly loopback `http://127.0.0.1:<port>/...`
/// daemon hook sink with `Authorization: Bearer <token>`.
pub fn post_hook_sync(url: &str, token: &str, body: &HookIngestBody) -> Result<u16> {
    let endpoint = parse_loopback_http_url(url)?;
    let json = serde_json::to_vec(body)?;
    let mut stream = TcpStream::connect_timeout(&endpoint.addr, HOOK_IO_TIMEOUT)
        .map_err(|e| HrnError::Io(format!("connect hook sink `{}`: {e}", endpoint.addr)))?;
    let _ = stream.set_read_timeout(Some(HOOK_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HOOK_IO_TIMEOUT));

    let header = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Authorization: Bearer {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        endpoint.path,
        endpoint.host_header,
        token.trim(),
        json.len()
    );
    stream
        .write_all(header.as_bytes())
        .and_then(|()| stream.write_all(&json))
        .and_then(|()| stream.flush())
        .map_err(|e| HrnError::Io(format!("write hook sink request: {e}")))?;

    let mut resp_buf = [0u8; 512];
    let n = stream.read(&mut resp_buf).unwrap_or(0);
    let head = String::from_utf8_lossy(resp_buf.get(..n).unwrap_or_default());
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if (200..300).contains(&status) {
        Ok(status)
    } else {
        Err(HrnError::Io(format!(
            "hook sink returned HTTP {status} for `{url}`"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_loopback_hook_urls() {
        assert!(parse_loopback_http_url("http://example.com:8080/api/hooks/tab_1").is_err());
        assert!(parse_loopback_http_url("https://127.0.0.1:8080/api/hooks/tab_1").is_err());
        assert!(parse_loopback_http_url("http://127.0.0.1:8080/api/hooks/tab_1").is_ok());
    }

    #[test]
    fn parses_json_and_fallback_payloads() {
        assert_eq!(parse_hook_payload(b""), serde_json::json!({}));
        assert_eq!(
            parse_hook_payload(br#"{"event":"Stop","ok":true}"#),
            serde_json::json!({"event": "Stop", "ok": true})
        );
        assert_eq!(
            parse_hook_payload(b"plain log"),
            serde_json::json!({"raw": "plain log"})
        );
    }
}
