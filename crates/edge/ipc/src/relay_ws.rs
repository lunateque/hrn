//! Loopback RFC 6455 WebSocket server acceptor with bearer-token authentication.
//!
//! Used by `hrn browser-relay serve --stdio` to expose a local CDP WebSocket bridge to `hrn`,
//! delegating RFC 6455 framing and `Sec-WebSocket-Accept` hashing to [`hrn_edge_http`].

use crate::auth::ct_eq;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hrn_edge_http::{DEFAULT_MAX_WS_MESSAGE_BYTES, WsCodecReader, WsCodecWriter, WsConfig, WsRole};
pub use hrn_edge_http::{WsEvent as ServerWsEvent, ws_accept_key};
use hrn_kernel::{HrnError, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

/// Maximum HTTP upgrade header size accepted (64 KiB).
const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;
/// Maximum WebSocket payload accepted (32 MiB — accommodates full-page PNG screenshots).
const MAX_WS_MESSAGE_BYTES: usize = DEFAULT_MAX_WS_MESSAGE_BYTES;

/// An authenticated server-side RFC 6455 WebSocket connection.
pub struct ServerWs {
    path: String,
    reader: ServerWsReader,
    writer: ServerWsWriter,
}

impl ServerWs {
    /// Request path (without query string), e.g. `"/control"` or `"/tab/42"`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Split into independent read and write halves.
    pub fn into_split(self) -> (ServerWsReader, ServerWsWriter) {
        (self.reader, self.writer)
    }
}

/// Read half of [`ServerWs`], backed by the shared [`WsCodecReader`].
pub struct ServerWsReader(WsCodecReader<OwnedReadHalf>);

/// Write half of [`ServerWs`], backed by the shared [`WsCodecWriter`].
pub struct ServerWsWriter(WsCodecWriter<OwnedWriteHalf>);

impl ServerWsWriter {
    /// Send an unmasked RFC 6455 UTF-8 text frame.
    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.0.send_text(text).await
    }

    /// Send an unmasked RFC 6455 binary frame.
    pub async fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        self.0.send_binary(data).await
    }

    /// Send an unmasked RFC 6455 ping frame.
    pub async fn send_ping(&mut self, payload: &[u8]) -> Result<()> {
        self.0.send_ping(payload).await
    }

    /// Send an unmasked RFC 6455 pong frame.
    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<()> {
        self.0.send_pong(payload).await
    }

    /// Send an unmasked RFC 6455 close frame.
    pub async fn send_close(&mut self) -> Result<()> {
        self.0.send_close().await
    }
}

impl ServerWsReader {
    /// Read the next message, Ping, or Close frame.
    pub async fn next_event(&mut self) -> Result<ServerWsEvent> {
        self.0.next_event().await
    }
}

/// Complete an RFC 6455 HTTP/1.1 upgrade on `stream`, verifying `expected_token` via either
/// `?token=<tok>` query parameter or `Authorization: Bearer <tok>` header.
///
/// # Errors
///
/// Returns an error if the HTTP request is malformed, authentication fails, or the client
/// did not supply `Sec-WebSocket-Key`.
pub async fn accept_loopback_ws(mut stream: TcpStream, expected_token: &str) -> Result<ServerWs> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 2048];
    let split = loop {
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
        if raw.len() > MAX_HTTP_HEAD_BYTES {
            let _ = stream
                .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\n\r\n")
                .await;
            return Err(HrnError::Tool("relay ws headers too large".to_owned()));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| HrnError::Io(format!("relay ws handshake read failed: {e}")))?;
        if n == 0 {
            return Err(HrnError::Io("relay ws closed before handshake".to_owned()));
        }
        if let Some(slice) = chunk.get(..n) {
            raw.extend_from_slice(slice);
        }
    };

    let head = String::from_utf8_lossy(raw.get(..split).unwrap_or_default()).into_owned();
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or_default();
    let target = req_line.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q)),
        None => (target.to_owned(), None),
    };

    let mut ws_key: Option<String> = None;
    let mut auth_token: Option<String> = query.and_then(extract_query_token);
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let name = k.trim();
            let val = v.trim();
            if name.eq_ignore_ascii_case("sec-websocket-key") {
                ws_key = Some(val.to_owned());
            } else if name.eq_ignore_ascii_case("authorization")
                && let Some(tok) = val.strip_prefix("Bearer ")
            {
                auth_token = Some(tok.trim().to_owned());
            }
        }
    }

    let authorized = auth_token
        .as_deref()
        .is_some_and(|tok| ct_eq(tok.as_bytes(), expected_token.as_bytes()));
    if !authorized {
        let _ = stream
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Err(HrnError::Auth("relay ws unauthorized".to_owned()));
    }

    let Some(key) = ws_key else {
        let _ = stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Err(HrnError::Tool(
            "relay ws missing Sec-WebSocket-Key".to_owned(),
        ));
    };

    let accept = ws_accept_key(&key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream
        .write_all(resp.as_bytes())
        .await
        .map_err(|e| HrnError::Io(format!("relay ws upgrade write failed: {e}")))?;

    let leftover = raw.get(split + 4..).unwrap_or_default().to_vec();
    let (read_half, write_half) = stream.into_split();
    Ok(ServerWs {
        path,
        reader: ServerWsReader(WsCodecReader::new(
            read_half,
            leftover,
            WsConfig::server(MAX_WS_MESSAGE_BYTES),
        )),
        writer: ServerWsWriter(WsCodecWriter::new(write_half, WsRole::Server)),
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn extract_query_token(query: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "token" && !v.is_empty()).then(|| v.to_owned())
    })
}

/// Decode standard Base64 (ignoring ASCII whitespace). Used to derive Chrome extension IDs
/// from pinned SPKI public keys.
pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let cleaned: String = input.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    B64.decode(cleaned.as_bytes())
        .map_err(|e| HrnError::Config(format!("invalid base64: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_vector_matches() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn base64_roundtrips_with_whitespace() {
        let raw = b"hello hrn browser relay";
        let enc = B64.encode(raw);
        let spaced = format!("  {enc}\r\n");
        assert_eq!(base64_decode(&spaced).expect("decode"), raw);
        assert!(base64_decode("!!!invalid!!!").is_err());
    }
}
