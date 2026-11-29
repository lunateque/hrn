//! Unified pure-Rust RFC 6455 WebSocket codec (Text + Binary, Client + Server) over any
//! `AsyncRead + AsyncWrite + Unpin` stream, plus `hyper` HTTP/1.1 upgrade helpers and the
//! workspace's single `Sec-WebSocket-Accept` SHA-1 + Base64 implementation.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hrn_kernel::{HrnError, Result};
use http::{HeaderValue, Response, StatusCode, header};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

/// RFC 6455 §1.3 WebSocket handshake GUID.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Default maximum single WebSocket message accepted (32 MiB — accommodates CDP PNG screenshots).
pub const DEFAULT_MAX_WS_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
/// RFC 6455 §5.5 maximum payload size for control frames (Close, Ping, Pong).
const MAX_CONTROL_FRAME_BYTES: usize = 125;

/// Compute the RFC 6455 §1.3 `Sec-WebSocket-Accept` header value for `sec_websocket_key`.
#[must_use]
pub fn ws_accept_key(sec_websocket_key: &str) -> String {
    let trimmed = sec_websocket_key.trim();
    let mut input = Vec::with_capacity(trimmed.len() + WS_GUID.len());
    input.extend_from_slice(trimmed.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    B64.encode(sha1(&input))
}

/// Pure safe Rust RFC 3174 SHA-1 used strictly for the RFC 6455 WebSocket handshake accept key.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut sched = [0u32; 80];
        for (idx, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            if let Some(slot) = sched.get_mut(idx) {
                *slot = u32::from_be_bytes(*word);
            }
        }
        for idx in 16..80 {
            let mixed = sched.get(idx - 3).copied().unwrap_or(0)
                ^ sched.get(idx - 8).copied().unwrap_or(0)
                ^ sched.get(idx - 14).copied().unwrap_or(0)
                ^ sched.get(idx - 16).copied().unwrap_or(0);
            if let Some(slot) = sched.get_mut(idx) {
                *slot = mixed.rotate_left(1);
            }
        }
        let [mut ra, mut rb, mut rc, mut rd, mut re] = state;
        for (idx, &wi) in sched.iter().enumerate() {
            let (round_f, round_k) = match idx {
                0..=19 => ((rb & rc) | ((!rb) & rd), 0x5a82_7999_u32),
                20..=39 => (rb ^ rc ^ rd, 0x6ed9_eba1_u32),
                40..=59 => ((rb & rc) | (rb & rd) | (rc & rd), 0x8f1b_bcdc_u32),
                _ => (rb ^ rc ^ rd, 0xca62_c1d6_u32),
            };
            let temp = ra
                .rotate_left(5)
                .wrapping_add(round_f)
                .wrapping_add(re)
                .wrapping_add(round_k)
                .wrapping_add(wi);
            re = rd;
            rd = rc;
            rc = rb.rotate_left(30);
            rb = ra;
            ra = temp;
        }
        for (slot, delta) in state.iter_mut().zip([ra, rb, rc, rd, re]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 20];
    for (idx, word) in state.iter().enumerate() {
        if let Some(dst) = out.get_mut(idx * 4..idx * 4 + 4) {
            dst.copy_from_slice(&word.to_be_bytes());
        }
    }
    out
}

/// Build an HTTP/1.1 `101 Switching Protocols` response for a validated `Sec-WebSocket-Key`.
pub fn ws_upgrade_response<B>(sec_websocket_key: &str, empty_body: B) -> Response<B> {
    let accept = ws_accept_key(sec_websocket_key);
    let mut resp = Response::new(empty_body);
    *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = resp.headers_mut();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    if let Ok(val) = HeaderValue::from_str(&accept) {
        headers.insert("sec-websocket-accept", val);
    }
    resp
}

/// Role of a WebSocket endpoint per RFC 6455 §5.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsRole {
    /// Client endpoint: masks all outbound frames with 32-bit OS CSPRNG keys.
    Client,
    /// Server endpoint: sends unmasked outbound frames and unmasks inbound client frames.
    Server,
}

/// Framing limits and validation options for a WebSocket stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WsConfig {
    /// Endpoint role controlling outbound masking behavior.
    pub role: WsRole,
    /// Maximum reassembled inbound message size in bytes.
    pub max_message_bytes: usize,
    /// Reject unmasked inbound frames with [`HrnError::Auth`] (RFC 6455 §5.1 server rule).
    pub require_masked_inbound: bool,
}

impl WsConfig {
    /// Standard client configuration (masks outbound frames, accepts unmasked server frames,
    /// 32 MiB message limit).
    #[must_use]
    pub const fn client() -> Self {
        Self {
            role: WsRole::Client,
            max_message_bytes: DEFAULT_MAX_WS_MESSAGE_BYTES,
            require_masked_inbound: false,
        }
    }

    /// Standard RFC 6455 server configuration (unmasked outbound frames, requires masked inbound
    /// client frames, explicit `max_message_bytes` cap).
    #[must_use]
    pub const fn server(max_message_bytes: usize) -> Self {
        Self {
            role: WsRole::Server,
            max_message_bytes,
            require_masked_inbound: true,
        }
    }

    /// Override whether unmasked inbound frames are rejected.
    #[must_use]
    pub const fn with_require_masked_inbound(mut self, require: bool) -> Self {
        self.require_masked_inbound = require;
        self
    }
}

/// RFC 6455 wire frame opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WsOpcode {
    /// Continuation frame (`0x0`).
    Continuation = 0x0,
    /// UTF-8 text frame (`0x1`).
    Text = 0x1,
    /// Binary data frame (`0x2`).
    Binary = 0x2,
    /// Connection close control frame (`0x8`).
    Close = 0x8,
    /// Ping control frame (`0x9`).
    Ping = 0x9,
    /// Pong control frame (`0xA`).
    Pong = 0xA,
}

impl WsOpcode {
    fn from_u8(raw: u8) -> Result<Self> {
        match raw {
            0x0 => Ok(Self::Continuation),
            0x1 => Ok(Self::Text),
            0x2 => Ok(Self::Binary),
            0x8 => Ok(Self::Close),
            0x9 => Ok(Self::Ping),
            0xA => Ok(Self::Pong),
            _ => Err(HrnError::Tool(format!("unsupported ws opcode {raw:#x}"))),
        }
    }

    const fn is_control(self) -> bool {
        (self as u8) >= 0x8
    }
}

/// One decoded RFC 6455 wire frame (prior to multi-fragment reassembly).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsFrame {
    /// Whether this frame completes the current message (`FIN` bit).
    pub fin: bool,
    /// Frame opcode.
    pub opcode: WsOpcode,
    /// Unmasked payload bytes.
    pub payload: Vec<u8>,
}

/// One decoded message or control event returned by [`WsCodecReader::next_event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsEvent {
    /// Complete UTF-8 text message (reassembled across continuation frames if fragmented).
    Text(String),
    /// Complete binary message (reassembled across continuation frames if fragmented).
    Binary(Vec<u8>),
    /// Inbound Ping payload (caller should reply via `send_pong`).
    Ping(Vec<u8>),
    /// Clean Close frame or EOF.
    Closed,
}

/// Alias emphasizing message-level semantics for [`WsEvent`].
pub type WsMessage = WsEvent;

/// Generic bidirectional RFC 6455 WebSocket codec over any `AsyncRead + AsyncWrite + Unpin` stream.
pub struct WsCodec<IO> {
    reader: WsCodecReader<ReadHalf<IO>>,
    writer: WsCodecWriter<WriteHalf<IO>>,
}

impl<IO: AsyncRead + AsyncWrite + Unpin> WsCodec<IO> {
    /// Wrap an upgraded stream with optional leftover bytes buffered during the HTTP handshake.
    pub fn from_io(io: IO, leftover: Vec<u8>, config: WsConfig) -> Self {
        let (read_half, write_half) = tokio::io::split(io);
        Self {
            reader: WsCodecReader::new(read_half, leftover, config),
            writer: WsCodecWriter::new(write_half, config.role),
        }
    }

    /// Construct a client-role codec with [`WsConfig::client`].
    pub fn client(io: IO, leftover: Vec<u8>) -> Self {
        Self::from_io(io, leftover, WsConfig::client())
    }

    /// Construct a server-role codec with [`WsConfig::server`].
    pub fn server(io: IO, max_message_bytes: usize) -> Self {
        Self::from_io(io, Vec::new(), WsConfig::server(max_message_bytes))
    }

    /// Tighten or adjust the maximum inbound message size enforced by the reader.
    pub fn set_max_message_bytes(&mut self, max_bytes: usize) {
        self.reader.set_max_message_bytes(max_bytes);
    }

    /// Split into independent read and write halves for concurrent I/O.
    pub fn into_split(self) -> (WsCodecReader<ReadHalf<IO>>, WsCodecWriter<WriteHalf<IO>>) {
        (self.reader, self.writer)
    }

    /// Send a UTF-8 text frame.
    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.writer.send_text(text).await
    }

    /// Send an opaque binary frame.
    pub async fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        self.writer.send_binary(data).await
    }

    /// Send a Ping control frame (payload truncated to RFC 6455's 125-byte cap).
    pub async fn send_ping(&mut self, payload: &[u8]) -> Result<()> {
        self.writer.send_ping(payload).await
    }

    /// Send a Pong control frame (payload truncated to RFC 6455's 125-byte cap).
    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<()> {
        self.writer.send_pong(payload).await
    }

    /// Send a clean RFC 6455 Close frame.
    pub async fn send_close(&mut self) -> Result<()> {
        self.writer.send_close().await
    }

    /// Read the next message or Ping/Close control event.
    pub async fn next_event(&mut self) -> Result<WsEvent> {
        self.reader.next_event().await
    }

    /// Receive the next complete UTF-8 text message (automatically replying to Ping frames).
    pub async fn recv_text(&mut self) -> Result<Option<String>> {
        self.reader.recv_text(Some(&mut self.writer)).await
    }

    /// Receive the next complete binary message (automatically replying to Ping frames).
    pub async fn recv_binary(&mut self) -> Result<Option<Vec<u8>>> {
        self.reader.recv_binary(Some(&mut self.writer)).await
    }
}

/// Read-ahead buffer size for [`WsCodecReader`] to amortize syscalls across small headers/frames.
const WS_READ_BUF_BYTES: usize = 32 * 1024;
/// Payload reads at or above this threshold read directly into the destination payload buffer.
const WS_DIRECT_READ_THRESHOLD: usize = 8 * 1024;
/// Upper bound on retained [`WsCodecWriter`] scratch buffer capacity after a large frame.
const WS_WRITE_BUF_MAX_RETAIN: usize = 256 * 1024;
/// Target capacity when shrinking an oversized [`WsCodecWriter`] scratch buffer.
const WS_WRITE_BUF_SHRINK_TO: usize = 64 * 1024;

/// Apply RFC 6455 XOR masking/unmasking in 4-byte chunks without unsafe code.
fn apply_ws_mask(data: &mut [u8], mask: [u8; 4]) {
    let mask_u32 = u32::from_ne_bytes(mask);
    let (chunks, remainder) = data.as_chunks_mut::<4>();
    for chunk in chunks {
        let word = u32::from_ne_bytes(*chunk) ^ mask_u32;
        *chunk = word.to_ne_bytes();
    }
    for (dst, &m) in remainder.iter_mut().zip(mask.iter()) {
        *dst ^= m;
    }
}

/// Write half of a generic RFC 6455 WebSocket codec.
pub struct WsCodecWriter<W> {
    inner: W,
    role: WsRole,
    write_buf: Vec<u8>,
}

impl<W: AsyncWrite + Unpin> WsCodecWriter<W> {
    /// Create a new writer wrapping `inner` with client or server masking semantics.
    pub const fn new(inner: W, role: WsRole) -> Self {
        Self {
            inner,
            role,
            write_buf: Vec::new(),
        }
    }

    /// Send a UTF-8 text frame (`0x1`).
    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.write_raw_frame(true, WsOpcode::Text, text.as_bytes())
            .await
    }

    /// Send a binary frame (`0x2`).
    pub async fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        self.write_raw_frame(true, WsOpcode::Binary, data).await
    }

    /// Send a Ping control frame (`0x9`), capped at RFC 6455 §5.5's 125-byte control limit.
    pub async fn send_ping(&mut self, payload: &[u8]) -> Result<()> {
        let capped = payload
            .get(..payload.len().min(MAX_CONTROL_FRAME_BYTES))
            .unwrap_or_default();
        self.write_raw_frame(true, WsOpcode::Ping, capped).await
    }

    /// Send a Pong control frame (`0xA`), capped at RFC 6455 §5.5's 125-byte control limit.
    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<()> {
        let capped = payload
            .get(..payload.len().min(MAX_CONTROL_FRAME_BYTES))
            .unwrap_or_default();
        self.write_raw_frame(true, WsOpcode::Pong, capped).await
    }

    /// Send a clean Close control frame (`0x8`).
    pub async fn send_close(&mut self) -> Result<()> {
        self.write_raw_frame(true, WsOpcode::Close, &[]).await
    }

    /// Send an explicit [`WsFrame`] (useful for fragmented frames or low-level protocol tests).
    pub async fn send_frame(&mut self, frame: &WsFrame) -> Result<()> {
        if frame.opcode.is_control()
            && (!frame.fin || frame.payload.len() > MAX_CONTROL_FRAME_BYTES)
        {
            return Err(HrnError::Tool(
                "invalid RFC 6455 control frame (fragmented or >125 bytes)".to_owned(),
            ));
        }
        self.write_raw_frame(frame.fin, frame.opcode, &frame.payload)
            .await
    }

    async fn write_raw_frame(&mut self, fin: bool, opcode: WsOpcode, payload: &[u8]) -> Result<()> {
        let mask_bit: u8 = match self.role {
            WsRole::Client => 0x80,
            WsRole::Server => 0x00,
        };
        let extra = if self.role == WsRole::Client { 14 } else { 10 };
        self.write_buf.clear();
        self.write_buf.reserve(extra + payload.len());
        let fin_bit: u8 = if fin { 0x80 } else { 0x00 };
        self.write_buf.push(fin_bit | ((opcode as u8) & 0x0F));

        let len = payload.len();
        if len < 126 {
            self.write_buf
                .push(mask_bit | u8::try_from(len).unwrap_or(0));
        } else if let Ok(len16) = u16::try_from(len) {
            self.write_buf.push(mask_bit | 0x7E);
            self.write_buf.extend_from_slice(&len16.to_be_bytes());
        } else {
            self.write_buf.push(mask_bit | 0x7F);
            self.write_buf
                .extend_from_slice(&(len as u64).to_be_bytes());
        }

        match self.role {
            WsRole::Client => {
                let mut mask = [0u8; 4];
                getrandom::getrandom(&mut mask)
                    .map_err(|e| HrnError::Tool(format!("ws mask rng failed: {e}")))?;
                self.write_buf.extend_from_slice(&mask);
                let payload_start = self.write_buf.len();
                self.write_buf.extend_from_slice(payload);
                if let Some(masked) = self.write_buf.get_mut(payload_start..) {
                    apply_ws_mask(masked, mask);
                }
            }
            WsRole::Server => {
                self.write_buf.extend_from_slice(payload);
            }
        }

        let res = self
            .inner
            .write_all(&self.write_buf)
            .await
            .map_err(|e| HrnError::Tool(format!("ws write failed: {e}")));
        if self.write_buf.capacity() > WS_WRITE_BUF_MAX_RETAIN {
            self.write_buf.clear();
            self.write_buf.shrink_to(WS_WRITE_BUF_SHRINK_TO);
        }
        res?;
        self.inner
            .flush()
            .await
            .map_err(|e| HrnError::Tool(format!("ws flush failed: {e}")))?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum FragKind {
    Text,
    Binary,
}

/// Read half of a generic RFC 6455 WebSocket codec.
pub struct WsCodecReader<R> {
    inner: R,
    buffered: Vec<u8>,
    pos: usize,
    valid_len: usize,
    config: WsConfig,
    assembled: Vec<u8>,
    frag_kind: Option<FragKind>,
}

impl<R: AsyncRead + Unpin> WsCodecReader<R> {
    /// Create a new reader over `inner` with optional `leftover` handshake bytes and `config`.
    pub const fn new(inner: R, leftover: Vec<u8>, config: WsConfig) -> Self {
        let valid_len = leftover.len();
        Self {
            inner,
            buffered: leftover,
            pos: 0,
            valid_len,
            config,
            assembled: Vec::new(),
            frag_kind: None,
        }
    }

    /// Adjust the maximum inbound message size enforced by this reader.
    pub fn set_max_message_bytes(&mut self, max_bytes: usize) {
        self.config.max_message_bytes = max_bytes;
    }

    /// Read a single wire [`WsFrame`], enforcing masking, RFC 6455 §5.5 control frame limits,
    /// and `max_message_bytes` BEFORE allocating payload memory.
    pub async fn read_frame(&mut self) -> Result<Option<WsFrame>> {
        let mut hdr = [0u8; 2];
        if !self.read_exact_or_eof(&mut hdr).await? {
            return Ok(None);
        }
        let [b0, b1] = hdr;
        let fin = (b0 & 0x80) != 0;
        let opcode = WsOpcode::from_u8(b0 & 0x0F)?;
        let masked = (b1 & 0x80) != 0;
        if self.config.require_masked_inbound && !masked {
            return Err(HrnError::Auth("unmasked client WebSocket frame".to_owned()));
        }
        let len7 = b1 & 0x7F;
        let payload_len: usize = match len7 {
            0..=125 => usize::from(len7),
            126 => {
                let mut b = [0u8; 2];
                self.read_exact_required(&mut b).await?;
                usize::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                self.read_exact_required(&mut b).await?;
                usize::try_from(u64::from_be_bytes(b))
                    .map_err(|_| HrnError::Tool("ws frame length overflow".to_owned()))?
            }
            _ => 0,
        };

        if opcode.is_control() {
            if !fin || payload_len > MAX_CONTROL_FRAME_BYTES {
                return Err(HrnError::Tool(
                    "invalid RFC 6455 control frame (fragmented or >125 bytes)".to_owned(),
                ));
            }
        } else if payload_len > self.config.max_message_bytes
            || self.assembled.len().saturating_add(payload_len) > self.config.max_message_bytes
        {
            return Err(HrnError::Tool(format!(
                "ws message exceeded {} byte limit",
                self.config.max_message_bytes
            )));
        }

        let mask_key = if masked {
            let mut m = [0u8; 4];
            self.read_exact_required(&mut m).await?;
            Some(m)
        } else {
            None
        };

        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            self.read_exact_required(&mut payload).await?;
        }
        if let Some(m) = mask_key {
            apply_ws_mask(&mut payload, m);
        }
        Ok(Some(WsFrame {
            fin,
            opcode,
            payload,
        }))
    }

    /// Read the next complete Text/Binary message or Ping/Close control event.
    ///
    /// Fragment assembly state lives on `self` so RFC 6455–legal control frames (Ping/Pong)
    /// interleaved between data fragments preserve the in-progress message.
    pub async fn next_event(&mut self) -> Result<WsEvent> {
        loop {
            let Some(frame) = self.read_frame().await? else {
                return Ok(WsEvent::Closed);
            };
            match frame.opcode {
                WsOpcode::Close => return Ok(WsEvent::Closed),
                WsOpcode::Ping => return Ok(WsEvent::Ping(frame.payload)),
                WsOpcode::Pong => {}
                WsOpcode::Text => {
                    if let Some(ev) = finish_or_buffer(
                        FragKind::Text,
                        frame.fin,
                        frame.payload,
                        &mut self.assembled,
                        &mut self.frag_kind,
                    )? {
                        return Ok(ev);
                    }
                }
                WsOpcode::Binary => {
                    if let Some(ev) = finish_or_buffer(
                        FragKind::Binary,
                        frame.fin,
                        frame.payload,
                        &mut self.assembled,
                        &mut self.frag_kind,
                    )? {
                        return Ok(ev);
                    }
                }
                WsOpcode::Continuation => {
                    let Some(kind) = self.frag_kind else {
                        return Err(HrnError::Tool(
                            "unexpected ws continuation frame".to_owned(),
                        ));
                    };
                    self.assembled.extend_from_slice(&frame.payload);
                    if frame.fin {
                        self.frag_kind = None;
                        return decode_complete(kind, std::mem::take(&mut self.assembled));
                    }
                }
            }
        }
    }

    /// Receive the next complete UTF-8 text message, replying to Pings if `writer` is provided.
    pub async fn recv_text<W: AsyncWrite + Unpin>(
        &mut self,
        mut writer: Option<&mut WsCodecWriter<W>>,
    ) -> Result<Option<String>> {
        loop {
            match self.next_event().await? {
                WsEvent::Text(t) => return Ok(Some(t)),
                WsEvent::Binary(_) => {}
                WsEvent::Ping(p) => {
                    if let Some(w) = writer.as_deref_mut() {
                        w.send_pong(&p).await?;
                    }
                }
                WsEvent::Closed => return Ok(None),
            }
        }
    }

    /// Receive the next complete binary message, replying to Pings if `writer` is provided.
    pub async fn recv_binary<W: AsyncWrite + Unpin>(
        &mut self,
        mut writer: Option<&mut WsCodecWriter<W>>,
    ) -> Result<Option<Vec<u8>>> {
        loop {
            match self.next_event().await? {
                WsEvent::Binary(b) => return Ok(Some(b)),
                WsEvent::Text(_) => {}
                WsEvent::Ping(p) => {
                    if let Some(w) = writer.as_deref_mut() {
                        w.send_pong(&p).await?;
                    }
                }
                WsEvent::Closed => return Ok(None),
            }
        }
    }

    async fn read_exact_or_eof(&mut self, dst: &mut [u8]) -> Result<bool> {
        let mut filled = 0usize;
        while filled < dst.len() {
            if self.pos < self.valid_len {
                let avail = self.valid_len - self.pos;
                let take = avail.min(dst.len() - filled);
                if let (Some(src), Some(out)) = (
                    self.buffered.get(self.pos..self.pos + take),
                    dst.get_mut(filled..filled + take),
                ) {
                    out.copy_from_slice(src);
                }
                self.pos += take;
                filled += take;
                if self.pos >= self.valid_len {
                    self.pos = 0;
                    self.valid_len = 0;
                }
                continue;
            }
            let remaining = dst.len() - filled;
            if remaining >= WS_DIRECT_READ_THRESHOLD {
                let Some(slice) = dst.get_mut(filled..) else {
                    break;
                };
                let n = self
                    .inner
                    .read(slice)
                    .await
                    .map_err(|e| HrnError::Tool(format!("ws read failed: {e}")))?;
                if n == 0 {
                    return if filled == 0 {
                        Ok(false)
                    } else {
                        Err(HrnError::Tool("ws unexpected EOF mid-frame".to_owned()))
                    };
                }
                filled += n;
                continue;
            }
            if self.buffered.len() < WS_READ_BUF_BYTES {
                self.buffered.resize(WS_READ_BUF_BYTES, 0);
            }
            let n = self
                .inner
                .read(&mut self.buffered)
                .await
                .map_err(|e| HrnError::Tool(format!("ws read failed: {e}")))?;
            self.pos = 0;
            self.valid_len = n;
            if n == 0 {
                return if filled == 0 {
                    Ok(false)
                } else {
                    Err(HrnError::Tool("ws unexpected EOF mid-frame".to_owned()))
                };
            }
        }
        Ok(true)
    }

    async fn read_exact_required(&mut self, dst: &mut [u8]) -> Result<()> {
        if self.read_exact_or_eof(dst).await? {
            Ok(())
        } else {
            Err(HrnError::Tool("ws unexpected EOF".to_owned()))
        }
    }
}

fn finish_or_buffer(
    kind: FragKind,
    fin: bool,
    payload: Vec<u8>,
    assembled: &mut Vec<u8>,
    frag_kind: &mut Option<FragKind>,
) -> Result<Option<WsEvent>> {
    if frag_kind.is_some() {
        return Err(HrnError::Tool(
            "unexpected new ws data frame before continuation finished".to_owned(),
        ));
    }
    if fin {
        return decode_complete(kind, payload).map(Some);
    }
    *assembled = payload;
    *frag_kind = Some(kind);
    Ok(None)
}

fn decode_complete(kind: FragKind, data: Vec<u8>) -> Result<WsEvent> {
    match kind {
        FragKind::Text => {
            let text = String::from_utf8(data)
                .map_err(|e| HrnError::Tool(format!("ws invalid UTF-8: {e}")))?;
            Ok(WsEvent::Text(text))
        }
        FragKind::Binary => Ok(WsEvent::Binary(data)),
    }
}

/// Server-side WebSocket stream over an upgraded `hyper` HTTP/1.1 connection.
pub type UpgradedWsStream = WsCodec<TokioIo<Upgraded>>;
/// Read half of an upgraded `hyper` HTTP/1.1 server WebSocket connection.
pub type UpgradedWsReader = WsCodecReader<ReadHalf<TokioIo<Upgraded>>>;
/// Write half of an upgraded `hyper` HTTP/1.1 server WebSocket connection.
pub type UpgradedWsWriter = WsCodecWriter<WriteHalf<TokioIo<Upgraded>>>;

/// Split an upgraded `hyper` HTTP/1.1 stream into RFC 6455 server-role reader and writer halves.
#[must_use]
pub fn split_upgraded_ws(
    upgraded: Upgraded,
    max_message_bytes: usize,
) -> (UpgradedWsReader, UpgradedWsWriter) {
    WsCodec::server(TokioIo::new(upgraded), max_message_bytes).into_split()
}

/// Underlying client WebSocket transport (plain TCP for `ws://`, rustls TLS for `wss://`).
pub(crate) enum WsIo {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for WsIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WsIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Connected RFC 6455 client WebSocket stream over `ws://` or `wss://`.
pub struct WsStream(WsCodec<WsIo>);

impl WsStream {
    pub(crate) fn from_io(io: WsIo, leftover: Vec<u8>) -> Self {
        Self(WsCodec::client(io, leftover))
    }

    /// Tighten the maximum inbound message size enforced by the reader.
    pub fn set_max_message_bytes(&mut self, max_bytes: usize) {
        self.0.set_max_message_bytes(max_bytes);
    }

    /// Split into independent read and write halves for concurrent request/event handling.
    pub fn into_split(self) -> (WsReader, WsWriter) {
        let (r, w) = self.0.into_split();
        (WsReader(r), WsWriter(w))
    }

    /// Send a UTF-8 text frame.
    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.0.send_text(text).await
    }

    /// Send an opaque binary frame.
    pub async fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        self.0.send_binary(data).await
    }

    /// Send a Ping control frame.
    pub async fn send_ping(&mut self, payload: &[u8]) -> Result<()> {
        self.0.send_ping(payload).await
    }

    /// Send a clean RFC 6455 Close frame.
    pub async fn send_close(&mut self) -> Result<()> {
        self.0.send_close().await
    }

    /// Read the next message or control event.
    pub async fn next_event(&mut self) -> Result<WsEvent> {
        self.0.next_event().await
    }

    /// Receive the next complete UTF-8 text message (automatically replying to Ping frames).
    pub async fn recv_text(&mut self) -> Result<Option<String>> {
        self.0.recv_text().await
    }

    /// Receive the next complete binary message (automatically replying to Ping frames).
    pub async fn recv_binary(&mut self) -> Result<Option<Vec<u8>>> {
        self.0.recv_binary().await
    }
}

/// Write half of a connected [`WsStream`].
pub struct WsWriter(WsCodecWriter<WriteHalf<WsIo>>);

impl WsWriter {
    /// Send a masked RFC 6455 text frame.
    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.0.send_text(text).await
    }

    /// Send a masked RFC 6455 binary frame.
    pub async fn send_binary(&mut self, data: &[u8]) -> Result<()> {
        self.0.send_binary(data).await
    }

    /// Send a masked RFC 6455 ping frame.
    pub async fn send_ping(&mut self, payload: &[u8]) -> Result<()> {
        self.0.send_ping(payload).await
    }

    /// Send a masked RFC 6455 pong frame.
    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<()> {
        self.0.send_pong(payload).await
    }

    /// Send a masked RFC 6455 close frame.
    pub async fn send_close(&mut self) -> Result<()> {
        self.0.send_close().await
    }
}

/// Read half of a connected [`WsStream`].
pub struct WsReader(WsCodecReader<ReadHalf<WsIo>>);

impl WsReader {
    /// Tighten the maximum inbound message size enforced by this reader.
    pub fn set_max_message_bytes(&mut self, max_bytes: usize) {
        self.0.set_max_message_bytes(max_bytes);
    }

    /// Read the next data message or Ping/Close control frame.
    pub async fn next_event(&mut self) -> Result<WsEvent> {
        self.0.next_event().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn loopback_ws_pair() -> (WsStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (client, server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let client = client.expect("connect");
        let (server, _) = server.expect("accept");
        (WsStream::from_io(WsIo::Plain(client), Vec::new()), server)
    }

    #[test]
    fn ws_accept_key_matches_rfc6455_section_1_3_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        // Leading/trailing whitespace in HTTP header value is trimmed.
        assert_eq!(
            ws_accept_key("  dGhlIHNhbXBsZSBub25jZQ== \r\n"),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[tokio::test]
    async fn unified_codec_roundtrips_text_binary_ping_pong_and_close() {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let mut client = WsCodec::client(client_io, Vec::new());
        let mut server = WsCodec::server(server_io, 128 * 1024);

        let srv_task = tokio::spawn(async move {
            // 1. Masked client text frame -> server unmasks & echoes unmasked.
            assert_eq!(
                server.next_event().await.expect("srv text"),
                WsEvent::Text("hello unified ws".to_owned())
            );
            server.send_text("ack text").await.expect("srv send text");

            // 2. Masked client binary frame (>64 KiB exercises 16-bit extended length).
            let bin = match server.next_event().await.expect("srv bin") {
                WsEvent::Binary(b) => b,
                other => panic!("expected Binary, got {other:?}"),
            };
            assert_eq!(bin.len(), 70_000);
            server.send_binary(&bin).await.expect("srv send bin");

            // 3. Ping -> Pong (plus verify Pong truncation to 125 bytes does not fail).
            assert_eq!(
                server.next_event().await.expect("srv ping"),
                WsEvent::Ping(b"hb".to_vec())
            );
            server
                .send_pong(&[b'p'; 200])
                .await
                .expect("srv send pong capped");
            server.send_ping(b"srv-hb").await.expect("srv send ping");

            // 4. Close.
            assert_eq!(
                server.next_event().await.expect("srv close"),
                WsEvent::Closed
            );
            server.send_close().await.expect("srv send close");
        });

        client
            .send_text("hello unified ws")
            .await
            .expect("cli send text");
        assert_eq!(
            client.next_event().await.expect("cli text"),
            WsEvent::Text("ack text".to_owned())
        );

        let big_bin = vec![0xABu8; 70_000];
        client
            .send_binary(&big_bin)
            .await
            .expect("cli send big bin");
        assert_eq!(
            client.next_event().await.expect("cli big bin"),
            WsEvent::Binary(big_bin)
        );

        client.send_ping(b"hb").await.expect("cli send ping");
        // Server's Pong is silently absorbed; next visible event is server's Ping.
        assert_eq!(
            client.next_event().await.expect("cli recv srv ping"),
            WsEvent::Ping(b"srv-hb".to_vec())
        );
        client.send_close().await.expect("cli close");
        assert_eq!(
            client.next_event().await.expect("cli closed"),
            WsEvent::Closed
        );

        srv_task.await.expect("server task");
    }

    #[tokio::test]
    async fn server_codec_handles_fragmentation_masking_and_size_caps() {
        // 1. Server rejects unmasked client frames when require_masked_inbound = true.
        let (mut tx, rx) = tokio::io::duplex(4096);
        let mut srv_reader = WsCodecReader::new(rx, Vec::new(), WsConfig::server(4096));
        tx.write_all(&[0x81, 2, b'h', b'i'])
            .await
            .expect("unmasked");
        let err = srv_reader
            .next_event()
            .await
            .expect_err("must reject unmasked client frame");
        assert!(matches!(err, HrnError::Auth(_)), "{err:?}");

        // 2. Client fragmented Text with interleaved Ping reassembles cleanly on server.
        let (cli_io, srv_io) = tokio::io::duplex(4096);
        let (_, mut cli_w) = WsCodec::client(cli_io, Vec::new()).into_split();
        let (mut srv_r, _) = WsCodec::server(srv_io, 4096).into_split();
        cli_w
            .send_frame(&WsFrame {
                fin: false,
                opcode: WsOpcode::Text,
                payload: b"frag-1-".to_vec(),
            })
            .await
            .expect("f1");
        cli_w.send_ping(b"mid").await.expect("ping");
        cli_w
            .send_frame(&WsFrame {
                fin: true,
                opcode: WsOpcode::Continuation,
                payload: b"frag-2".to_vec(),
            })
            .await
            .expect("f2");
        assert_eq!(
            srv_r.next_event().await.expect("ping"),
            WsEvent::Ping(b"mid".to_vec())
        );
        assert_eq!(
            srv_r.next_event().await.expect("text"),
            WsEvent::Text("frag-1-frag-2".to_owned())
        );

        // 3. Oversized data message exceeds max_message_bytes cap.
        let (cli_io, srv_io) = tokio::io::duplex(4096);
        let (_, mut cli_w) = WsCodec::client(cli_io, Vec::new()).into_split();
        let (mut srv_r, _) = WsCodec::server(srv_io, 16).into_split();
        cli_w.send_binary(&[0u8; 32]).await.expect("oversize");
        assert!(srv_r.next_event().await.is_err());
    }

    #[tokio::test]
    async fn ws_reader_rejects_invalid_control_frames_and_preserves_interleaved_fragments() {
        // 1. Interleaved Ping between data fragment 1 and continuation frame preserves full message.
        let (ws, mut srv) = loopback_ws_pair().await;
        let (mut reader, _writer) = ws.into_split();
        let writer_task = tokio::spawn(async move {
            // Binary fragment 1 (fin=0, opcode=2): "hello "
            srv.write_all(&[0x02, 6, b'h', b'e', b'l', b'l', b'o', b' '])
                .await
                .expect("f1");
            // Interleaved Ping (fin=1, opcode=9): "ok"
            srv.write_all(&[0x89, 2, b'o', b'k']).await.expect("ping");
            // Continuation final fragment (fin=1, opcode=0): "world"
            srv.write_all(&[0x80, 5, b'w', b'o', b'r', b'l', b'd'])
                .await
                .expect("f2");
            srv.flush().await.expect("flush");
        });
        assert_eq!(
            reader.next_event().await.expect("ev1"),
            WsEvent::Ping(b"ok".to_vec())
        );
        assert_eq!(
            reader.next_event().await.expect("ev2"),
            WsEvent::Binary(b"hello world".to_vec())
        );
        let _ = writer_task.await;

        // 2. Oversized Ping (>125 bytes) is rejected per RFC 6455 §5.5.
        let (ws, mut srv) = loopback_ws_pair().await;
        let (mut reader, _writer) = ws.into_split();
        let mut big_ping = vec![0x89, 126, 0, 126];
        big_ping.extend_from_slice(&[b'x'; 126]);
        srv.write_all(&big_ping).await.expect("big ping");
        assert!(reader.next_event().await.is_err());

        // 3. Fragmented control frame (fin=0, opcode=9) is rejected per RFC 6455 §5.5.
        let (ws, mut srv) = loopback_ws_pair().await;
        let (mut reader, _writer) = ws.into_split();
        srv.write_all(&[0x09, 2, b'h', b'i'])
            .await
            .expect("frag ping");
        assert!(reader.next_event().await.is_err());
    }

    #[tokio::test]
    async fn ws_codec_buffered_burst_and_odd_length_masking_roundtrip() {
        let (cli_io, srv_io) = tokio::io::duplex(64 * 1024);
        let (_, mut cli_w) = WsCodec::client(cli_io, Vec::new()).into_split();
        let (mut srv_r, _) = WsCodec::server(srv_io, 1024 * 1024).into_split();

        let sizes = [0usize, 1, 2, 3, 4, 5, 125, 126, 127, 4097, 16_385];
        let send_task = tokio::spawn(async move {
            for &len in &sizes {
                let payload: Vec<u8> = (0..len)
                    .map(|i| u8::try_from(i % 251).unwrap_or(0))
                    .collect();
                cli_w.send_binary(&payload).await.expect("send");
            }
            cli_w.send_close().await.expect("close");
        });

        for &len in &sizes {
            let expected: Vec<u8> = (0..len)
                .map(|i| u8::try_from(i % 251).unwrap_or(0))
                .collect();
            assert_eq!(
                srv_r.next_event().await.expect("recv"),
                WsEvent::Binary(expected)
            );
        }
        assert_eq!(srv_r.next_event().await.expect("eof"), WsEvent::Closed);
        let _ = send_task.await;
    }
}
