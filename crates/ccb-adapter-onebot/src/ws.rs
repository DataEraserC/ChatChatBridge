//! 最小 WebSocket 客户端（RFC 6455，仅 ws:// 文本帧）。
//!
//! 只够连 OneBot 11 的正向 WS 服务端；因为仓库依赖离线、不引 tungstenite，
//! 这里自带握手与帧编解码。支持分片、ping/pong、close。

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsError {
    BadUrl(String),
    Connect(String),
    Handshake(String),
    Closed,
    Transport(String),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsError::BadUrl(m) => write!(f, "bad url: {m}"),
            WsError::Connect(m) => write!(f, "connect failed: {m}"),
            WsError::Handshake(m) => write!(f, "handshake failed: {m}"),
            WsError::Closed => write!(f, "websocket closed"),
            WsError::Transport(m) => write!(f, "transport error: {m}"),
        }
    }
}

impl std::error::Error for WsError {}

pub struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
    closed: bool,
    fragments: Vec<u8>,
    fragment_opcode: Option<u8>,
}

impl WsClient {
    pub fn connect(url: &str, token: Option<&str>) -> Result<Self, WsError> {
        let (host, port, path) = parse_url(url)?;
        let mut stream = TcpStream::connect((host.as_str(), port))
            .map_err(|e| WsError::Connect(format!("{host}:{port}: {e}")))?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| WsError::Connect(e.to_string()))?;

        let key = fresh_key();
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
        );
        if let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .map_err(|e| WsError::Handshake(e.to_string()))?;

        let mut raw = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| WsError::Handshake(e.to_string()))?;
            if n == 0 {
                return Err(WsError::Handshake("closed before response".into()));
            }
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = find_header_end(&raw) {
                break pos;
            }
            if raw.len() > 64 * 1024 {
                return Err(WsError::Handshake("response headers too large".into()));
            }
        };

        let header_text = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let mut lines = header_text.split("\r\n");
        let status = lines.next().unwrap_or_default();
        if !status.contains(" 101 ") && !status.ends_with(" 101") {
            return Err(WsError::Handshake(format!("unexpected status: {status}")));
        }
        let expected_accept = base64_encode(&sha1(format!("{key}{WS_GUID}").as_bytes()));
        let mut accept_ok = false;
        for line in lines {
            if let Some((name, value)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("sec-websocket-accept")
            {
                accept_ok = value.trim() == expected_accept;
            }
        }
        if !accept_ok {
            return Err(WsError::Handshake(
                "missing or wrong Sec-WebSocket-Accept".into(),
            ));
        }

        let leftover = raw[header_end + 4..].to_vec();
        Ok(Self {
            stream,
            buf: leftover,
            closed: false,
            fragments: Vec::new(),
            fragment_opcode: None,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// 读取下一条完整文本消息；超时返回 `Ok(None)`。
    pub fn read_text(&mut self, timeout: Duration) -> Result<Option<String>, WsError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.parse_frame()? {
                Frame::Text(text) => return Ok(Some(text)),
                Frame::Complete => continue,
                Frame::NeedMore => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(None);
                    }
                    let remaining = deadline - now;
                    self.fill(remaining)?;
                }
                Frame::Closed => {
                    self.closed = true;
                    return Err(WsError::Closed);
                }
            }
        }
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), WsError> {
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_pong(&mut self, payload: &[u8]) -> Result<(), WsError> {
        self.send_frame(0xA, payload)
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsError> {
        if self.closed {
            return Err(WsError::Closed);
        }
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        let mask = fresh_mask();
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[i % 4]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| WsError::Transport(e.to_string()))
    }

    fn fill(&mut self, timeout: Duration) -> Result<(), WsError> {
        let _ = self
            .stream
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))));
        let mut chunk = [0u8; 4096];
        match self.stream.read(&mut chunk) {
            Ok(0) => {
                self.closed = true;
                Err(WsError::Closed)
            }
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(())
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(()),
            Err(e) => Err(WsError::Transport(e.to_string())),
        }
    }

    fn parse_frame(&mut self) -> Result<Frame, WsError> {
        if self.buf.len() < 2 {
            return Ok(Frame::NeedMore);
        }
        let b0 = self.buf[0];
        let b1 = self.buf[1];
        let fin = b0 & 0x80 != 0;
        let opcode = b0 & 0x0f;
        let masked = b1 & 0x80 != 0;
        let mut offset = 2usize;
        let len = match b1 & 0x7f {
            126 => {
                if self.buf.len() < offset + 2 {
                    return Ok(Frame::NeedMore);
                }
                let v = u16::from_be_bytes([self.buf[offset], self.buf[offset + 1]]) as usize;
                offset += 2;
                v
            }
            127 => {
                if self.buf.len() < offset + 8 {
                    return Ok(Frame::NeedMore);
                }
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&self.buf[offset..offset + 8]);
                offset += 8;
                u64::from_be_bytes(bytes) as usize
            }
            n => n as usize,
        };
        let mask = if masked {
            if self.buf.len() < offset + 4 {
                return Ok(Frame::NeedMore);
            }
            let m = [
                self.buf[offset],
                self.buf[offset + 1],
                self.buf[offset + 2],
                self.buf[offset + 3],
            ];
            offset += 4;
            Some(m)
        } else {
            None
        };
        if self.buf.len() < offset + len {
            return Ok(Frame::NeedMore);
        }
        let mut payload = self.buf[offset..offset + len].to_vec();
        self.buf.drain(..offset + len);
        if let Some(mask) = mask {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
        }

        match opcode {
            0x1 | 0x2 => {
                if fin {
                    if opcode == 0x1 {
                        return Ok(Frame::Text(String::from_utf8_lossy(&payload).into_owned()));
                    }
                    Ok(Frame::Complete)
                } else {
                    self.fragments = payload;
                    self.fragment_opcode = Some(opcode);
                    Ok(Frame::Complete)
                }
            }
            0x0 => {
                self.fragments.extend_from_slice(&payload);
                if fin {
                    let opcode = self.fragment_opcode.take().unwrap_or(0x1);
                    let data = std::mem::take(&mut self.fragments);
                    if opcode == 0x1 {
                        Ok(Frame::Text(String::from_utf8_lossy(&data).into_owned()))
                    } else {
                        Ok(Frame::Complete)
                    }
                } else {
                    Ok(Frame::Complete)
                }
            }
            0x8 => Ok(Frame::Closed),
            0x9 => {
                self.send_pong(&payload)?;
                Ok(Frame::Complete)
            }
            0xA => Ok(Frame::Complete),
            _ => Ok(Frame::Complete),
        }
    }
}

enum Frame {
    Text(String),
    Complete,
    NeedMore,
    Closed,
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_url(url: &str) -> Result<(String, u16, String), WsError> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| WsError::BadUrl(format!("only ws:// supported: {url}")))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(WsError::BadUrl(url.into()));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| WsError::BadUrl(format!("bad port in {url}")))?,
        ),
        None => (authority.to_string(), 80),
    };
    Ok((host, port, path.to_string()))
}

fn fresh_key() -> String {
    let mut seed = Vec::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    seed.extend_from_slice(&now.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let mut bytes = [0u8; 16];
        if f.read_exact(&mut bytes).is_ok() {
            seed = bytes.to_vec();
        }
    }
    base64_encode(&seed[..seed.len().min(16)])
}

fn fresh_mask() -> [u8; 4] {
    let key = fresh_key();
    let bytes = key.as_bytes();
    [
        bytes.first().copied().unwrap_or(1),
        bytes.get(1).copied().unwrap_or(2),
        bytes.get(2).copied().unwrap_or(3),
        bytes.get(3).copied().unwrap_or(4),
    ]
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_rfc_vector() {
        let digest = sha1(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn base64_known() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(
            base64_encode(&sha1(
                b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            )),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
