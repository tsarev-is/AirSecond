//! The receiver's control connection: RTSP requests, plain at first and in
//! HAP frames once pairing has been verified.

use super::crypto::{Cipher, TAG, counter, hkdf};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const USER_AGENT: &str = "AirPlay/935.7.1";
const FRAME: usize = 1024;
const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Room for a decoded property list. Real ones take a few kilobytes.
const MAX_DECODED: u64 = 8 * 1024 * 1024;
/// Roughly what a decoded value takes besides its text or data.
const VALUE: u64 = 64;

/// A reply whose status is not 2xx. The connection stays usable after it.
#[derive(Debug)]
pub struct Refused {
    pub request: String,
    pub status: u16,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the receiver answered {} with status {}", self.request, self.status)
    }
}

impl std::error::Error for Refused {}

/// The status of a refusal anywhere in an error's chain.
pub fn refusal(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<Refused>().map(|refused| refused.status)
}

/// A connection on which many small steps cannot take longer than allowed.
struct Line {
    stream: TcpStream,
    end: Option<Instant>,
}

impl Line {
    /// The time left for one step.
    fn left(&self) -> std::io::Result<Option<Duration>> {
        let left = self.end.map(|end| end.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) { Err(std::io::ErrorKind::TimedOut.into()) } else { Ok(left) }
    }
}

/// Sockets report the end of their patience as "would block".
fn late(error: std::io::Error) -> std::io::Error {
    if error.kind() == std::io::ErrorKind::WouldBlock { std::io::ErrorKind::TimedOut.into() } else { error }
}

impl Read for Line {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(self.left()?)?;
        self.stream.read(buffer).map_err(late)
    }
}

impl Write for Line {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(self.left()?)?;
        self.stream.write(data).map_err(late)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A byte stream carried in HAP frames: a little-endian length, then that many
/// sealed bytes. Each direction has its own key and message counter.
pub struct Framed {
    line: Line,
    ciphers: Option<Ciphers>,
    plain: Vec<u8>,
}

struct Ciphers {
    read: Cipher,
    write: Cipher,
    reads: u64,
    writes: u64,
}

impl Framed {
    pub fn plain(stream: TcpStream) -> Self {
        Self { line: Line { stream, end: None }, ciphers: None, plain: Vec::new() }
    }

    /// Whatever was read before is not protected, so there must not be any.
    pub fn encrypt(&mut self, read: &[u8; 32], write: &[u8; 32]) -> Result<()> {
        if !self.plain.is_empty() {
            bail!("the receiver sent more than it was asked for");
        }
        let (read, write) = (Cipher::new(read), Cipher::new(write));
        self.ciphers = Some(Ciphers { read, write, reads: 0, writes: 0 });
        Ok(())
    }

    /// Receives some bytes into the buffer.
    fn fill(&mut self) -> Result<()> {
        let Some(ciphers) = &mut self.ciphers else {
            let mut chunk = [0; 4096];
            let n = self.line.read(&mut chunk)?;
            if n == 0 {
                bail!("the receiver closed the connection");
            }
            self.plain.extend(&chunk[..n]);
            return Ok(());
        };
        let mut length = [0; 2];
        self.line.read_exact(&mut length)?;
        let size = u16::from_le_bytes(length) as usize;
        if size == 0 || size > MAX_HEADER {
            bail!("invalid encrypted frame of {size} bytes");
        }
        let mut sealed = vec![0; size + TAG];
        self.line.read_exact(&mut sealed)?;
        let plain = ciphers.read.open(counter(ciphers.reads), &sealed, &length)?;
        ciphers.reads += 1;
        self.plain.extend(plain);
        Ok(())
    }

    /// Reads one message: its header lines and its body.
    pub fn receive(&mut self) -> Result<(String, HashMap<String, String>, Vec<u8>)> {
        let end = loop {
            if let Some(at) = self.plain.windows(4).position(|w| w == b"\r\n\r\n") {
                break at;
            }
            if self.plain.len() > MAX_HEADER {
                bail!("the receiver's header is too long");
            }
            self.fill()?;
        };
        let head = String::from_utf8_lossy(&self.plain[..end]).into_owned();
        self.plain.drain(..end + 4);
        let mut lines = head.split("\r\n");
        let first = lines.next().unwrap_or_default().to_owned();
        let headers: HashMap<_, _> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        let length = match headers.get("content-length") {
            Some(value) => value.parse::<usize>().context("invalid Content-Length")?,
            None => 0,
        };
        if length > MAX_BODY {
            bail!("the receiver's message of {length} bytes is too long");
        }
        while self.plain.len() < length {
            self.fill()?;
        }
        Ok((first, headers, self.plain.drain(..length).collect()))
    }

    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        let Some(ciphers) = &mut self.ciphers else {
            return Ok(self.line.write_all(data)?);
        };
        let mut wire = Vec::with_capacity(data.len() + (data.len() / FRAME + 1) * (TAG + 2));
        for chunk in data.chunks(FRAME) {
            let length = (chunk.len() as u16).to_le_bytes();
            wire.extend(length);
            wire.extend(ciphers.write.seal(counter(ciphers.writes), chunk, &length));
            ciphers.writes += 1;
        }
        Ok(self.line.write_all(&wire)?)
    }
}

pub struct Control {
    framed: Framed,
    pub address: SocketAddr,
    sequence: u32,
    /// For one request and its answer.
    patience: Duration,
    /// Whether requests and answers may no longer match.
    broken: bool,
}

impl Control {
    pub fn connect(address: SocketAddr, timeout: Duration) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&address, timeout).with_context(|| format!("connect to {address}"))?;
        stream.set_nodelay(true)?;
        Ok(Self { framed: Framed::plain(stream), address, sequence: 0, patience: RESPONSE_TIMEOUT, broken: false })
    }

    /// Limits the time for a request, for addresses where anything may listen.
    pub fn hurry(&mut self, time: Duration) {
        self.patience = time;
    }

    /// Switches to encrypted frames under keys derived from `secret`.
    pub fn encrypt(&mut self, secret: &[u8]) -> Result<()> {
        let read = hkdf(secret, b"Control-Salt", b"Control-Read-Encryption-Key");
        let write = hkdf(secret, b"Control-Salt", b"Control-Write-Encryption-Key");
        self.framed.encrypt(&read, &write)
    }

    /// The connection itself, to end requests from outside.
    pub fn socket(&self) -> Result<TcpStream> {
        Ok(self.framed.line.stream.try_clone()?)
    }

    /// Sends a request and returns the body of the answer.
    pub fn request(
        &mut self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        content_type: &str,
        body: &[u8],
    ) -> Result<Vec<u8>> {
        if self.broken {
            bail!("the connection to the receiver broke earlier");
        }
        self.sequence += 1;
        let mut head = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: {USER_AGENT}\r\n", self.sequence);
        for (name, value) in headers {
            head += &format!("{name}: {value}\r\n");
        }
        if !body.is_empty() {
            head += &format!("Content-Type: {content_type}\r\n");
        }
        head += &format!("Content-Length: {}\r\n\r\n", body.len());
        let mut message = head.into_bytes();
        message.extend(body);

        let name = format!("{method} {uri}");
        // Only a complete answer shows that the connection is in order.
        self.broken = true;
        self.framed.line.end = Some(Instant::now() + self.patience);
        self.framed.send(&message).with_context(|| format!("send {name}"))?;
        let (first, headers, body) = self.framed.receive().with_context(|| format!("wait for the answer to {name}"))?;
        let status = first
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| anyhow!("unexpected answer to {name}: {first:?}"))?;
        log::debug!("{name} -> {status}, {} bytes", body.len());
        if headers.get("cseq").is_some_and(|number| *number != self.sequence.to_string()) {
            bail!("the receiver answered something other than {name}");
        }
        self.broken = false;
        if !(200..300).contains(&status) {
            return Err(Refused { request: name, status }.into());
        }
        Ok(body)
    }

    /// Sends a property list and decodes the one that comes back.
    pub fn exchange(&mut self, method: &str, uri: &str, request: &plist::Dictionary) -> Result<plist::Dictionary> {
        let mut body = Vec::new();
        plist::to_writer_binary(&mut body, request)?;
        let reply = self.request(method, uri, &[], "application/x-apple-binary-plist", &body)?;
        if reply.is_empty() {
            return Ok(plist::Dictionary::new());
        }
        decode(&reply).with_context(|| format!("decode the answer to {method}"))
    }
}

/// Decodes a property list from the network.
pub fn decode(data: &[u8]) -> Result<plist::Dictionary> {
    if data.starts_with(b"bplist") && decoded(data).is_none_or(|size| size > MAX_DECODED) {
        bail!("the receiver's property list is damaged");
    }
    Ok(plist::from_bytes(data)?)
}

/// Estimates how much memory a binary property list will take. Its lists refer to
/// their members, and may do so many times over, so that a short one can grow
/// without limit.
fn decoded(data: &[u8]) -> Option<u64> {
    let number = |at: usize, size: usize| -> Option<usize> {
        let bytes = data.get(at..at.checked_add(size)?).filter(|bytes| bytes.len() <= 8)?;
        usize::try_from(bytes.iter().fold(0u64, |value, byte| value << 8 | u64::from(*byte))).ok()
    };
    let trailer = data.len().checked_sub(32)?;
    let (offset_size, reference_size) = (number(trailer + 6, 1)?, number(trailer + 7, 1)?);
    let (count, top, table) = (number(trailer + 8, 8)?, number(trailer + 16, 8)?, number(trailer + 24, 8)?);
    if offset_size == 0 || reference_size == 0 || count > data.len() {
        return None;
    }
    // Its own size, and its members.
    let look = |object: usize| -> Option<(u64, Vec<usize>)> {
        if object >= count {
            return None;
        }
        let mut at = number(table.checked_add(object * offset_size)?, offset_size)?;
        let marker = number(at, 1)?;
        let kind = marker >> 4;
        // Data, text in two forms, and lists have a length.
        if !matches!(kind, 0x4 | 0x5 | 0x6 | 0xa | 0xc | 0xd) {
            return Some((VALUE, vec![]));
        }
        let mut length = marker & 0xf;
        at += 1;
        if length == 0xf {
            let size = 1 << (number(at, 1)? & 0xf);
            length = number(at + 1, size)?;
            at += 1 + size;
        }
        let length = length.checked_mul(if kind == 0xd { 2 } else { 1 }).filter(|length| *length <= data.len())?;
        if kind < 0xa {
            // A character of two bytes may take three.
            return Some((VALUE + length as u64 * if kind == 0x6 { 3 } else { 1 }, vec![]));
        }
        let members: Option<_> =
            (0..length).map(|member| number(at + member * reference_size, reference_size)).collect();
        Some((VALUE, members?))
    };
    fn total(
        object: usize,
        look: &dyn Fn(usize) -> Option<(u64, Vec<usize>)>,
        known: &mut HashMap<usize, u64>,
        depth: u32,
    ) -> Option<u64> {
        if let Some(size) = known.get(&object) {
            return Some(*size);
        }
        if depth > 32 {
            return None;
        }
        let (mut size, members) = look(object)?;
        for member in members {
            size = size.saturating_add(total(member, look, known, depth + 1)?);
        }
        known.insert(object, size);
        Some(size)
    }
    total(top, &look, &mut HashMap::new(), 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn frames_carry_long_messages_both_ways() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let mut framed = Framed::plain(listener.accept().unwrap().0);
            framed.encrypt(&[1; 32], &[2; 32]).unwrap();
            let (first, headers, body) = framed.receive().unwrap();
            assert_eq!(first, "SETUP x RTSP/1.0");
            assert_eq!(headers["cseq"], "1");
            framed.send(format!("RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes()).unwrap();
            framed.send(&body).unwrap();
        });
        let mut control = Control::connect(address, Duration::from_secs(1)).unwrap();
        control.framed.encrypt(&[2; 32], &[1; 32]).unwrap();
        let body: Vec<u8> = (0..5000u32).map(|n| n as u8).collect();
        assert_eq!(control.request("SETUP", "x", &[], "t", &body).unwrap(), body);
        peer.join().unwrap();
    }

    #[test]
    fn plaintext_does_not_pass_as_encrypted() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let mut framed = Framed::plain(listener.accept().unwrap().0);
            framed.receive().unwrap();
            let reply = "RTSP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n";
            framed.send(format!("{reply}{reply}").as_bytes()).unwrap();
        });
        let mut control = Control::connect(address, Duration::from_secs(1)).unwrap();
        control.request("POST", "x", &[], "", &[]).unwrap();
        assert!(control.encrypt(&[1; 32]).is_err());
        peer.join().unwrap();
    }

    #[test]
    fn lists_that_multiply_are_refused() {
        // Every list holds the next one eight times.
        let mut data = b"bplist00".to_vec();
        let mut offsets = vec![];
        for level in 0..20u8 {
            offsets.push(data.len() as u8);
            data.push(0xa8);
            data.extend([level + 1; 8]);
        }
        offsets.push(data.len() as u8);
        data.push(0x09);
        let table = data.len() as u64;
        data.extend(&offsets);
        data.extend([0, 0, 0, 0, 0, 0, 1, 1]);
        for number in [offsets.len() as u64, 0, table] {
            data.extend(number.to_be_bytes());
        }
        assert!(decoded(&data).unwrap() > 1 << 60);
        assert!(decode(&data).is_err());

        let mut inner = plist::Dictionary::new();
        inner.insert("list".into(), plist::Value::Array(vec![1.into(), "two".into()]));
        let mut data = vec![];
        plist::to_writer_binary(&mut data, &inner).unwrap();
        assert_eq!(decoded(&data), Some(5 * VALUE + 7));
        assert_eq!(decode(&data).unwrap(), inner);
        for length in 0..data.len() {
            assert!(decode(&data[..length]).is_err());
        }
    }

    #[test]
    fn data_that_multiplies_is_refused() {
        // One list that holds the same data 200 times.
        let mut data = b"bplist00".to_vec();
        data.extend([0xaf, 0x10, 200]);
        data.extend([1; 200]);
        let second = data.len() as u32;
        data.extend([0x4f, 0x12]);
        data.extend(100_000u32.to_be_bytes());
        data.extend([0; 100_000]);
        let table = data.len() as u64;
        data.extend([8u32, second].map(u32::to_be_bytes).concat());
        data.extend([0, 0, 0, 0, 0, 0, 4, 1]);
        data.extend([2, 0, table].map(u64::to_be_bytes).concat());
        assert_eq!(decoded(&data), Some(201 * VALUE + 200 * 100_000));
        assert!(decode(&data).is_err());
    }

    #[test]
    fn an_answer_in_drops_is_not_waited_for() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            while stream.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let mut control = Control::connect(address, Duration::from_secs(1)).unwrap();
        control.hurry(Duration::from_millis(200));
        let begin = Instant::now();
        assert!(control.request("GET", "x", &[], "", &[]).is_err());
        assert!(control.request("TEARDOWN", "x", &[], "", &[]).is_err());
        assert!(begin.elapsed() < Duration::from_millis(400));
        drop(control);
        peer.join().unwrap();
    }

    #[test]
    fn a_refusal_keeps_its_status() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let mut framed = Framed::plain(listener.accept().unwrap().0);
            framed.receive().unwrap();
            framed.send(b"RTSP/1.0 455 No\r\nContent-Length: 2\r\n\r\nno").unwrap();
        });
        let mut control = Control::connect(address, Duration::from_secs(1)).unwrap();
        let error = control.request("RECORD", "x", &[], "", &[]).unwrap_err().context("outer");
        assert_eq!(refusal(&error), Some(455));
        peer.join().unwrap();
    }
}
