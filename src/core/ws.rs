use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

pub struct WsReader {
    stream: BufReader<TcpStream>,
    max_message_bytes: usize,
}

pub struct WsWriter {
    stream: TcpStream,
    rng_state: u64,
}

fn random_bytes_16() -> [u8; 16] {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        return buf;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = u64::from(std::process::id());
    let lo = (nanos as u64) ^ pid.rotate_left(17);
    let hi = ((nanos >> 64) as u64) ^ pid.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    buf[..8].copy_from_slice(&lo.to_le_bytes());
    buf[8..].copy_from_slice(&hi.to_le_bytes());
    buf
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn connect_loopback(
    port: u16,
    ws_path: &str,
    connect_timeout: Duration,
) -> io::Result<(WsWriter, WsReader)> {
    if port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid loopback port 0",
        ));
    }
    if !ws_path.starts_with('/') || ws_path.chars().any(char::is_whitespace) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid websocket path",
        ));
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let seed_bytes = random_bytes_16();
    let key = base64_encode(&seed_bytes);
    let req = format!(
        "GET {ws_path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         \r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let mut total = reader.read_line(&mut status_line)?;
    if total == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "eof during websocket handshake",
        ));
    }
    if !status_line.contains(" 101 ") {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("websocket handshake failed: {}", status_line.trim()),
        ));
    }

    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof in websocket handshake headers",
            ));
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "websocket handshake headers too large",
            ));
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }

    let _ = reader.get_ref().set_read_timeout(None);
    let writer_stream = reader.get_ref().try_clone()?;
    let _ = writer_stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let mut seed_arr = [0u8; 8];
    seed_arr.copy_from_slice(&seed_bytes[..8]);
    let rng_state = u64::from_le_bytes(seed_arr) | 1;

    Ok((
        WsWriter {
            stream: writer_stream,
            rng_state,
        },
        WsReader {
            stream: reader,
            max_message_bytes: MAX_MESSAGE_BYTES,
        },
    ))
}

impl WsWriter {
    fn next_mask(&mut self) -> [u8; 4] {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        (x as u32).to_le_bytes()
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let len = payload.len();
        let mut header = Vec::with_capacity(14);
        header.push(0x80 | (opcode & 0x0F));
        if len < 126 {
            header.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = self.next_mask();
        header.extend_from_slice(&mask);
        self.stream.write_all(&header)?;

        let mut masked = Vec::with_capacity(len);
        for (i, &b) in payload.iter().enumerate() {
            masked.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&masked)?;
        self.stream.flush()
    }

    pub fn send_text(&mut self, text: &[u8]) -> io::Result<()> {
        self.write_frame(0x1, text)
    }

    pub fn send_pong(&mut self, payload: &[u8]) -> io::Result<()> {
        self.write_frame(0xA, payload)
    }

    pub fn close(&mut self) {
        let _ = self.write_frame(0x8, &[]);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl WsReader {
    fn read_exact_or_eof(&mut self, buf: &mut [u8]) -> io::Result<bool> {
        let mut filled = 0;
        while filled < buf.len() {
            match self.stream.read(&mut buf[filled..]) {
                Ok(0) => return Ok(false),
                Ok(n) => filled += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    }

    pub fn read_message(
        &mut self,
        responder: &Arc<Mutex<WsWriter>>,
    ) -> io::Result<Option<Vec<u8>>> {
        let mut msg_buf: Vec<u8> = Vec::new();
        let mut in_fragment = false;

        loop {
            let mut hdr = [0u8; 2];
            if !self.read_exact_or_eof(&mut hdr)? {
                return Ok(None);
            }
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let len_code = hdr[1] & 0x7F;

            let payload_len: usize = if len_code < 126 {
                len_code as usize
            } else if len_code == 126 {
                let mut ext = [0u8; 2];
                if !self.read_exact_or_eof(&mut ext)? {
                    return Ok(None);
                }
                u16::from_be_bytes(ext) as usize
            } else {
                let mut ext = [0u8; 8];
                if !self.read_exact_or_eof(&mut ext)? {
                    return Ok(None);
                }
                let raw = u64::from_be_bytes(ext);
                if raw > self.max_message_bytes as u64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "websocket frame exceeds maximum size",
                    ));
                }
                raw as usize
            };

            if payload_len > self.max_message_bytes
                || (!matches!(opcode, 0x8..=0xA)
                    && msg_buf.len().saturating_add(payload_len) > self.max_message_bytes)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "websocket message exceeds maximum size",
                ));
            }

            let mut mask = [0u8; 4];
            if masked && !self.read_exact_or_eof(&mut mask)? {
                return Ok(None);
            }

            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 && !self.read_exact_or_eof(&mut payload)? {
                return Ok(None);
            }
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
            }

            match opcode {
                0x8 => return Ok(None),
                0x9 => {
                    if let Ok(mut w) = responder.lock() {
                        let _ = w.send_pong(&payload);
                    }
                }
                0xA => {}
                0x1 | 0x2 => {
                    msg_buf = payload;
                    if fin {
                        return Ok(Some(msg_buf));
                    }
                    in_fragment = true;
                }
                0x0 if in_fragment => {
                    msg_buf.extend_from_slice(&payload);
                    if fin {
                        return Ok(Some(msg_buf));
                    }
                }
                _ => {}
            }
        }
    }
}
