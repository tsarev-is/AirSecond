//! One mirroring session: opened in two steps, because the receiver may only
//! know its display after the first, then fed with pictures.

use super::clock::{self, TimeServer};
use super::control::{Control, Framed, refusal};
use super::crypto::{Cipher, TAG, counter, hkdf, random, uuid};
use super::info::{Info, Size, integer};
use super::pairing::Pairing;
use super::picture::{Codec, Description, Packager};
use super::sound::{COPIES, Link, RATE, SAMPLES, Sound};
use anyhow::{Context, Result, anyhow, bail};
use plist::{Dictionary, Value};
use std::io::{IoSlice, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const SOURCE_VERSION: &str = "980.71.1";
const HEADER: usize = 128;
/// The format's number: ALAC, 44100 Hz, 16 bits, two channels.
const ALAC: u32 = 0x4_0000;
/// Sound takes this much longer than the picture it belongs to. Nobody notices,
/// and televisions need more time for it.
pub const SOUND_LAG: Duration = Duration::from_millis(60);
/// Room for several 2160p pictures, so that a short stall does not reach the encoder.
const SEND_BUFFER: usize = 256 * 1024;
/// Pictures that wait here are late already, so newer ones are skipped instead.
const UNSENT: libc::c_int = 64 * 1024;
/// By default the kernel repeats a lost packet after 200 ms at the earliest and
/// doubles the wait every time, so that a short outage turns into a long one.
/// Option numbers from linux/tcp.h.
const TCP_RTO_MAX_MS: libc::c_int = 44;
const TCP_RTO_MIN_US: libc::c_int = 45;
const RETRANSMIT_US: libc::c_int = 40_000;
/// The least that the kernel takes.
const RETRANSMIT_LIMIT_MS: libc::c_int = 1000;
const STALLED: Duration = Duration::from_secs(5);
/// How long a receiver may take before it reads evenly.
pub const OPENING: Duration = Duration::from_secs(3);
/// Waits that are worth explaining in the log.
const NOTABLE: Duration = Duration::from_millis(250);

/// The receiver closed the stream, usually because its user did.
#[derive(Debug)]
pub struct Ended;

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the receiver ended the session")
    }
}

impl std::error::Error for Ended {}

fn dictionary<const N: usize>(entries: [(&str, Value); N]) -> Dictionary {
    entries.into_iter().map(|(key, value)| (key.to_owned(), value)).collect()
}

fn number(value: impl Into<u64>) -> Value {
    Value::Integer(value.into().into())
}

fn port(reply: &Dictionary, key: &str) -> Option<u16> {
    integer(reply.get(key)).and_then(|port| u16::try_from(port).ok()).filter(|port| *port > 0)
}

fn stream_id() -> u64 {
    u64::from_le_bytes(random()) >> 1
}

fn with_stream(mut request: Dictionary, stream: Dictionary) -> Dictionary {
    request.insert("streams".into(), Value::Array(vec![stream.into()]));
    request
}

/// Samples in a stretch of time.
fn samples(time: Duration) -> u64 {
    (time.as_secs_f64() * f64::from(RATE)) as u64
}

/// Sound sockets, the second for the clock and for repeats.
fn sound_sockets(like: IpAddr) -> Result<(UdpSocket, UdpSocket)> {
    Ok((UdpSocket::bind(clock::any(like))?, UdpSocket::bind(clock::any(like))?))
}

/// The entry of the given type in a reply about streams.
fn stream_of(reply: &Dictionary, kind: u64) -> Option<&Dictionary> {
    let streams = reply.get("streams")?.as_array()?;
    streams.iter().filter_map(Value::as_dictionary).find(|stream| integer(stream.get("type")) == Some(kind))
}

/// Where sound goes. It is only there if the receiver takes a format that this
/// program can send.
pub type SoundOutput = Arc<Mutex<Sound>>;

/// Answers that mean "this order or shape of requests is not supported".
fn unsupported(error: &anyhow::Error) -> bool {
    matches!(refusal(error), Some(400 | 405 | 406 | 415 | 455 | 501))
}

/// A verified connection that is not showing anything yet.
pub struct Connection {
    control: Control,
    secret: [u8; 32],
    pub info: Info,
}

impl Connection {
    /// Connects to the receiver with the given device ID.
    pub fn open(address: SocketAddr, id: &str, pairing: &Pairing) -> Result<Self> {
        let mut control = Control::connect(address, Duration::from_secs(4))?;
        let info = Info::fetch(&mut control)?;
        if !info.device_id.eq_ignore_ascii_case(id) {
            bail!("another receiver, {}, has the address {address} now", info.name);
        }
        if !info.modern_pairing() {
            bail!("{} needs FairPlay, which this program does not support", info.name);
        }
        let secret = pairing.connect(&mut control, &info)?;
        Ok(Self { control, secret, info })
    }

    /// The session as it is before the receiver knows of it, and its description.
    fn prepare(self, latency: Duration) -> Result<(Reserved, Dictionary)> {
        let Self { control, secret, info } = self;
        let receiver = control.address;
        let clock = TimeServer::start(receiver.ip())?;
        let device: String = {
            let mut mac: [u8; 6] = random();
            mac[0] = 2;
            mac.map(|byte| format!("{byte:02X}")).join(":")
        };
        let request = dictionary([
            ("deviceID", device.clone().into()),
            ("macAddress", device.into()),
            ("sessionUUID", uuid().to_uppercase().into()),
            ("sourceVersion", SOURCE_VERSION.into()),
            ("timingProtocol", "NTP".into()),
            ("timingPort", number(clock.port()?)),
            ("osBuildVersion", "13F69".into()),
            ("model", "Linux".into()),
            ("name", "Linux".into()),
        ]);
        let id = stream_id();
        let reserved = Reserved {
            line: control.socket()?,
            broken: false,
            uri: format!("rtsp://{receiver}/{id}"),
            control: Arc::new(Mutex::new(control)),
            open: false,
            secret,
            info,
            clock,
            latency,
            id,
            root: None,
            record: true,
            events: None,
            probed: false,
            alive: None,
            lost: Arc::default(),
        };
        Ok((reserved, request))
    }

    /// Reserves the receiver. It leaves what it was showing at this point.
    pub fn reserve(self, latency: Duration) -> Result<Reserved> {
        let (mut reserved, mut request) = self.prepare(latency)?;
        request.insert("isScreenMirroringSession".into(), true.into());
        reserved.root = Some(request.clone());
        let mut first = request;
        first.insert("updateSessionRequest".into(), false.into());
        first.insert("combinedGetInfoWithControlSetup".into(), true.into());
        match reserved.setup(&reserved.uri.clone(), &first) {
            Ok(reply) => {
                reserved.root = None;
                reserved.record = reply.get("skipRecord").and_then(Value::as_boolean) != Some(true);
                match reply.get("info").and_then(Value::as_dictionary).filter(|info| info.contains_key("displays")) {
                    // The nested description leaves out what has not changed.
                    Some(update) if update.contains_key("features") => reserved.info = Info::parse(update),
                    _ => {
                        let info = Info::fetch(&mut reserved.lock())?;
                        reserved.info = info;
                    }
                }
            }
            // Older receivers learn about the session from its first stream.
            Err(error) if unsupported(&error) => log::debug!("the receiver wants streams first: {error:#}"),
            Err(error) => return Err(error),
        }
        reserved.keep_alive()?;
        Ok(reserved)
    }

    /// Uses the receiver as a loudspeaker, without a picture.
    pub fn listen(self, latency: Duration) -> Result<Listening> {
        let (mut reserved, request) = self.prepare(latency)?;
        let uri = reserved.uri.clone();
        let root = match reserved.setup(&uri, &request) {
            Ok(_) => {
                reserved.lock().request("RECORD", &uri, &[], "", &[]).context("start playing")?;
                Dictionary::new()
            }
            // Older receivers learn about the session from its stream.
            Err(error) if unsupported(&error) => request,
            Err(error) => return Err(error),
        };
        reserved.keep_alive()?;
        let late = !root.is_empty();
        let (data, control) = sound_sockets(reserved.peer())?;
        let key = random::<32>();
        let request = with_stream(
            root,
            dictionary([
                ("type", number(96u8)),
                ("streamConnectionID", number(reserved.id)),
                ("ct", number(2u8)),
                ("spf", number(SAMPLES as u64)),
                ("sr", number(RATE)),
                ("audioFormat", number(ALAC)),
                ("audioMode", "default".into()),
                ("isMedia", true.into()),
                ("shk", Value::Data(key.to_vec())),
                ("controlPort", number(control.local_addr()?.port())),
                ("dataPort", number(data.local_addr()?.port())),
                ("latencyMin", number(samples(latency).min(u64::from(RATE) / 4))),
                ("latencyMax", number(samples(latency))),
                ("supportsDynamicStreamID", false.into()),
            ]),
        );
        let reply = reserved.setup(&uri, &request)?;
        let link = reserved.link(&reply, (data, control), key, false)?.context("the receiver takes no sound")?;
        if late {
            reserved.lock().request("RECORD", &uri, &[], "", &[]).context("start playing")?;
        }
        reserved.wake_volume();
        reserved.lock().hurry(Duration::from_secs(5));
        Ok(Listening { sound: Arc::new(Mutex::new(Sound::new(link)?)), session: reserved })
    }
}

/// A receiver that plays sound.
pub struct Listening {
    pub sound: SoundOutput,
    session: Reserved,
}

impl Listening {
    /// Whether the receiver has gone, or its user has ended the session.
    pub fn lost(&self) -> bool {
        self.session.lost.load(Ordering::Relaxed)
    }
}

/// A receiver waiting for the picture.
pub struct Reserved {
    /// The control connection, to end requests that hang.
    line: TcpStream,
    /// Whether the network failed, so that a farewell would only take time.
    broken: bool,
    control: Arc<Mutex<Control>>,
    uri: String,
    /// Whether the receiver has a session that has to be ended.
    open: bool,
    secret: [u8; 32],
    pub info: Info,
    clock: TimeServer,
    latency: Duration,
    id: u64,
    /// Session fields still to be sent, together with the first stream.
    root: Option<Dictionary>,
    record: bool,
    events: Option<TcpStream>,
    probed: bool,
    /// Dropping this ends the keep-alive thread.
    alive: Option<Sender<()>>,
    /// Set when the receiver no longer answers.
    lost: Arc<AtomicBool>,
}

impl Reserved {
    fn lock(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn peer(&self) -> IpAddr {
        self.lock().address.ip()
    }

    fn setup(&mut self, uri: &str, request: &Dictionary) -> Result<Dictionary> {
        let reply = self.lock().exchange("SETUP", uri, request)?;
        log::debug!("SETUP: {:?}", reply.keys().collect::<Vec<_>>());
        self.open = true;
        let peer = self.peer();
        if let Some(port) = port(&reply, "timingPort").filter(|_| !self.probed) {
            self.probed = true;
            self.clock.probe((peer, port).into());
        }
        if let Some(port) = port(&reply, "eventPort").filter(|_| self.events.is_none()) {
            self.events = Some(events((peer, port).into(), &self.secret, self.lost.clone())?);
        }
        Ok(reply)
    }

    /// Receivers give up on a sender that is silent for a few seconds, and the
    /// desktop may be waiting for the user's permission.
    fn keep_alive(&mut self) -> Result<()> {
        let (alive, ended) = channel::<()>();
        let (control, lost) = (Arc::downgrade(&self.control), self.lost.clone());
        std::thread::Builder::new().name("feedback".into()).spawn(move || {
            use std::sync::mpsc::RecvTimeoutError::Timeout;
            while ended.recv_timeout(Duration::from_secs(2)) == Err(Timeout) {
                let Some(control) = control.upgrade() else { break };
                let reply = control.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).request(
                    "POST",
                    "/feedback",
                    &[],
                    "",
                    &[],
                );
                if let Err(error) = reply {
                    log::debug!("feedback: {error:#}");
                    if refusal(&error).is_none() {
                        lost.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        })?;
        self.alive = Some(alive);
        Ok(())
    }

    /// What it takes to send sound, if the receiver has opened ports for it.
    fn link(
        &self,
        reply: &Dictionary,
        (data, control): (UdpSocket, UdpSocket),
        key: [u8; 32],
        screen: bool,
    ) -> Result<Option<Link>> {
        let Some(stream) = stream_of(reply, 96) else { return Ok(None) };
        let connection = |kind: &str| {
            let all = stream.get("streamConnections")?.as_dictionary()?;
            port(all.get(kind)?.as_dictionary()?, "streamConnectionKeyPort")
        };
        let data_port = port(stream, "dataPort").or_else(|| connection("streamConnectionTypeRTP"));
        let control_port = port(stream, "controlPort").or_else(|| connection("streamConnectionTypeRTCP"));
        let (Some(data_port), Some(control_port)) = (data_port, control_port) else { return Ok(None) };
        let peer = self.peer();
        Ok(Some(Link {
            data,
            control,
            data_to: (peer, data_port).into(),
            control_to: (peer, control_port).into(),
            key,
            latency: if screen { self.latency + SOUND_LAG } else { self.latency },
            screen,
            source: if screen { 0 } else { self.id as u32 },
        }))
    }

    /// Some receivers stay silent until their volume has been set, so sets it to
    /// what it is.
    fn wake_volume(&self) {
        let mut control = self.lock();
        let answer = control.request("GET_PARAMETER", &self.uri, &[], "text/parameters", b"volume\r\n");
        let text = answer.map(|body| String::from_utf8_lossy(&body).into_owned());
        log::debug!("volume: {text:?}");
        let level = text.ok().and_then(|text| text.trim().strip_prefix("volume:")?.trim().parse::<f64>().ok());
        if let Some(level) = level.filter(|level| (-30.0..=0.0).contains(level)) {
            let body = format!("volume: {level:.6}\r\n");
            let set = control.request("SET_PARAMETER", &self.uri, &[], "text/parameters", body.as_bytes());
            log::debug!("set the volume to {level}: {}", set.is_ok());
        }
    }

    /// Describes a sound stream. Receivers do not show a screen without one, even
    /// if no sound is sent.
    fn sound(&self, control: u16, key: &[u8; 32], connections: bool) -> Dictionary {
        let (codec, samples, format) =
            if self.info.alac() { (2u8, SAMPLES as u32, ALAC) } else { (8, 480, 0x100_0000u32) };
        let mut stream = dictionary([
            ("type", number(96u8)),
            ("streamConnectionID", number(self.id)),
            ("ct", number(codec)),
            ("spf", number(samples)),
            ("sr", number(44100u32)),
            ("audioFormat", number(format)),
            ("audioMode", "default".into()),
            ("usingScreen", true.into()),
            ("latencyMin", number(0u8)),
            ("latencyMax", number(self::samples(self.latency + SOUND_LAG))),
            ("redundantAudio", number(COPIES)),
            ("shk", Value::Data(key.to_vec())),
        ]);
        if connections {
            let rtp = dictionary([("streamConnectionKeyUseStreamEncryptionKey", true.into())]);
            let rtcp = dictionary([("streamConnectionKeyPort", number(control))]);
            let both = dictionary([("streamConnectionTypeRTP", rtp.into()), ("streamConnectionTypeRTCP", rtcp.into())]);
            stream.insert("isMedia".into(), false.into());
            stream.insert("supportsDynamicStreamID".into(), true.into());
            stream.insert("streamConnections".into(), both.into());
        } else {
            stream.insert("controlPort".into(), number(control));
        }
        stream
    }

    /// Opens the picture stream.
    pub fn stream(mut self, codec: Codec) -> Result<Stream> {
        let uri = self.uri.clone();
        let sockets = sound_sockets(self.peer())?;
        let (key, port_number) = (random::<32>(), sockets.1.local_addr()?.port());
        let root = self.root.clone().unwrap_or_default();
        let preferred = self.info.stream_connections();
        let request = with_stream(root.clone(), self.sound(port_number, &key, preferred));
        let reply = match self.setup(&uri, &request) {
            Err(error) if unsupported(&error) => {
                let request = with_stream(root, self.sound(port_number, &key, !preferred));
                self.setup(&uri, &request)?
            }
            other => other?,
        };
        let sound = if self.info.alac() { self.link(&reply, sockets, key, true)? } else { None };
        if self.root.take().is_some() {
            let info = Info::fetch(&mut self.lock())?;
            self.info = info;
        }

        let id = stream_id();
        let stamps =
            ["SubSu", "BePxT", "AfPxT", "BefEn", "EmEnc"].map(|name| dictionary([("name", name.into())]).into());
        let request = with_stream(
            Dictionary::new(),
            dictionary([
                ("type", number(110u8)),
                ("streamConnectionID", number(id)),
                ("latencyMs", number(self.latency.as_millis() as u64)),
                ("timestampInfo", Value::Array(stamps.to_vec())),
                ("shk", Value::Data(random::<16>().to_vec())),
                ("shiv", Value::Data(random::<16>().to_vec())),
            ]),
        );
        let address = self.peer();
        let reply =
            self.setup(&format!("rtsp://{}/{id}", SocketAddr::new(address, self.lock().address.port())), &request)?;
        let data = stream_of(&reply, 110)
            .or_else(|| reply.get("streams")?.as_array()?.first()?.as_dictionary())
            .and_then(|stream| port(stream, "dataPort"))
            .context("the receiver offered no port for the picture")?;
        let socket = data_socket((address, data).into())?;
        if self.record {
            let session = uuid().to_uppercase();
            let headers = [("Session", &*session), ("Range", "npt=0-"), ("RTP-Info", "seq=0;rtptime=0")];
            self.lock().request("RECORD", &uri, &headers, "", &[]).context("start showing")?;
        }

        let salt = format!("DataStream-Salt{id}");
        let key = hkdf(&self.secret, salt.as_bytes(), b"DataStream-Output-Encryption-Key");
        if sound.is_some() {
            self.wake_volume();
        }
        self.lock().hurry(Duration::from_secs(5));
        Ok(Stream {
            fate: watch(&socket)?,
            opened: Instant::now(),
            before: counters(&socket),
            socket,
            sound: sound.map(Sound::new).transpose()?.map(|sound| Arc::new(Mutex::new(sound))),
            cipher: Cipher::new(&key),
            packager: Packager::new(codec),
            codec,
            sent: 0,
            ready: false,
            last_stamp: 0,
            heartbeat: Instant::now(),
            session: self,
        })
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        self.alive = None;
        if self.open && !self.broken {
            self.say_goodbye();
        }
        // Also ends a request that the keep-alive thread may be waiting for.
        let _ = self.line.shutdown(std::net::Shutdown::Both);
        if let Some(events) = &self.events {
            let _ = events.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Reserved {
    fn say_goodbye(&self) {
        let end = Instant::now() + Duration::from_millis(500);
        let mut control = loop {
            match self.control.try_lock() {
                Ok(control) => break control,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(_) if Instant::now() > end => return,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        control.hurry(Duration::from_millis(1500));
        match control.request("TEARDOWN", &self.uri, &[], "", &[]) {
            Ok(_) => log::debug!("session ended"),
            Err(error) => log::debug!("session did not end cleanly: {error:#}"),
        }
    }
}

/// Acknowledges the receiver's own requests.
fn events(address: SocketAddr, secret: &[u8], lost: Arc<AtomicBool>) -> Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(3)).context("open the event channel")?;
    let mut framed = Framed::plain(stream.try_clone()?);
    // The names are from the receiver's point of view.
    let read = hkdf(secret, b"Events-Salt", b"Events-Write-Encryption-Key");
    let write = hkdf(secret, b"Events-Salt", b"Events-Read-Encryption-Key");
    framed.encrypt(&read, &write)?;
    std::thread::Builder::new().name("events".into()).spawn(move || {
        while let Ok((request, headers, _)) = framed.receive() {
            log::debug!("receiver: {request}");
            let number = headers.get("cseq").map_or("0", String::as_str);
            let reply = format!("RTSP/1.0 200 OK\r\nCSeq: {number}\r\nContent-Length: 0\r\n\r\n");
            if framed.send(reply.as_bytes()).is_err() {
                break;
            }
        }
        lost.store(true, Ordering::Relaxed);
    })?;
    Ok(stream)
}

fn data_socket(address: SocketAddr) -> Result<TcpStream> {
    let socket = TcpStream::connect_timeout(&address, Duration::from_secs(4)).context("open the picture stream")?;
    socket.set_nodelay(true)?;
    socket.set_write_timeout(Some(STALLED))?;
    socket2::SockRef::from(&socket).set_send_buffer_size(SEND_BUFFER)?;
    for (name, option, value) in [
        ("TCP_NOTSENT_LOWAT", libc::TCP_NOTSENT_LOWAT, UNSENT),
        ("TCP_RTO_MIN_US", TCP_RTO_MIN_US, RETRANSMIT_US),
        ("TCP_RTO_MAX_MS", TCP_RTO_MAX_MS, RETRANSMIT_LIMIT_MS),
        ("TCP_USER_TIMEOUT", libc::TCP_USER_TIMEOUT, STALLED.as_millis() as libc::c_int),
    ] {
        // SAFETY: these options take a c_int, and `value` outlives the call.
        let result = unsafe {
            let size = size_of::<libc::c_int>() as libc::socklen_t;
            libc::setsockopt(socket.as_raw_fd(), libc::IPPROTO_TCP, option, (&raw const value).cast(), size)
        };
        if result != 0 {
            // Older kernels lack some. The stream works without them.
            log::info!("no {name}: {}", std::io::Error::last_os_error());
        }
    }
    Ok(socket)
}

/// The kernel's counters for a connection.
fn counters(socket: &TcpStream) -> libc::tcp_info {
    // SAFETY: all-zero bytes are a valid tcp_info, and the kernel writes at most
    // `size` bytes into it.
    unsafe {
        let mut info: libc::tcp_info = std::mem::zeroed();
        let mut size = size_of_val(&info) as libc::socklen_t;
        libc::getsockopt(socket.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_INFO, (&raw mut info).cast(), &mut size);
        info
    }
}

/// Whether an error means that the receiver, rather than the network, closed the
/// connection. It resets it when it closes without having read everything.
fn closed(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
    matches!(error.kind(), BrokenPipe | ConnectionReset)
}

/// What became of the picture stream, as far as reading from it tells.
#[derive(Default)]
struct Fate {
    ended: AtomicBool,
    failed: AtomicBool,
}

impl Fate {
    /// Explains a write that found the connection closed. The kernel tells the
    /// reason only once, and the reader may have got it.
    fn explain(&self, error: std::io::Error) -> anyhow::Error {
        std::thread::sleep(Duration::from_millis(50));
        if closed(&error) && !self.failed.load(Ordering::Relaxed) {
            return Ended.into();
        }
        anyhow!(error).context("the connection to the receiver broke")
    }
}

/// Notices when the receiver closes the stream.
fn watch(socket: &TcpStream) -> Result<Arc<Fate>> {
    let fate = Arc::new(Fate::default());
    let (mut reader, shared) = (socket.try_clone()?, fate.clone());
    std::thread::Builder::new().name("watch".into()).spawn(move || {
        let mut ignored = [0; 1024];
        loop {
            match reader.read(&mut ignored) {
                Ok(0) => break shared.ended.store(true, Ordering::Relaxed),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if closed(&error) => break shared.ended.store(true, Ordering::Relaxed),
                Err(error) => {
                    log::debug!("picture stream: {error}");
                    break shared.failed.store(true, Ordering::Relaxed);
                }
            }
        }
    })?;
    Ok(fate)
}

/// The open picture stream.
pub struct Stream {
    socket: TcpStream,
    fate: Arc<Fate>,
    /// Where sound for the picture goes.
    pub sound: Option<SoundOutput>,
    cipher: Cipher,
    packager: Packager,
    codec: Codec,
    sent: u64,
    ready: bool,
    last_stamp: u64,
    heartbeat: Instant,
    opened: Instant,
    /// The connection's counters as of the last report.
    before: libc::tcp_info,
    session: Reserved,
}

impl Stream {
    /// Sends one encoded picture that was captured `age` ago, and returns its
    /// size. Pictures that the receiver could not decode yet are left out.
    pub fn send(&mut self, encoded: &[u8], age: Duration) -> Result<Option<usize>> {
        if self.fate.ended.load(Ordering::Relaxed) {
            return Err(Ended.into());
        }
        let picture = self.packager.picture(encoded);
        if !picture.complete || !self.ready && !picture.key {
            return Ok(None);
        }
        let shown = clock::since_boot() + self.session.latency;
        let stamp = clock::fixed(shown.saturating_sub(age)).max(self.last_stamp + 1);
        self.last_stamp = stamp;
        if picture.key
            && let Some(description) = self.packager.description()?
        {
            self.describe(&description, stamp)?;
            self.ready = true;
        }
        if !self.ready {
            return Ok(None);
        }

        let mut header = [0; HEADER];
        header[..4].copy_from_slice(&((picture.payload.len() + TAG) as u32).to_le_bytes());
        header[5] = if picture.key { 0x10 } else { 0 };
        header[8..16].copy_from_slice(&stamp.to_le_bytes());
        let sealed = self.cipher.seal(counter(self.sent), &picture.payload, &header);
        self.sent += 1;
        self.write(&header, &sealed)?;
        if self.heartbeat.elapsed() >= Duration::from_secs(1) {
            self.heartbeat = Instant::now();
            let mut beat = [0; HEADER];
            beat[4] = 2;
            beat[6] = 0x1e;
            self.write(&beat, &[])?;
        }
        Ok(Some(sealed.len()))
    }

    fn describe(&mut self, description: &Description, stamp: u64) -> Result<()> {
        let mut header = [0; HEADER];
        header[..4].copy_from_slice(&(description.data.len() as u32).to_le_bytes());
        header[4] = 1;
        header[6] = if self.codec == Codec::Hevc { 0x1e } else { 0x16 };
        header[7] = 1;
        header[8..16].copy_from_slice(&stamp.to_le_bytes());
        let Size { width, height } = description.size;
        // Encoded size, then the size of the source and target rectangles.
        for at in [16, 40, 56] {
            header[at..at + 4].copy_from_slice(&(width as f32).to_le_bytes());
            header[at + 4..at + 8].copy_from_slice(&(height as f32).to_le_bytes());
        }
        log::debug!("describing {} at {}", self.codec, description.size);
        self.write(&header, &description.data)
    }

    /// Sends one message whole, since the receiver could not find the next one
    /// otherwise.
    fn write(&mut self, header: &[u8], payload: &[u8]) -> Result<()> {
        let started = Instant::now();
        let result = self.write_all(header, payload, started + STALLED);
        if result.as_ref().is_err_and(|error| !error.is::<Ended>()) {
            self.session.broken = true;
        }
        let waited = started.elapsed();
        if waited >= NOTABLE {
            let now = counters(&self.socket);
            let lost = now.tcpi_total_retrans.saturating_sub(self.before.tcpi_total_retrans);
            let full = Duration::from_micros(now.tcpi_rwnd_limited.saturating_sub(self.before.tcpi_rwnd_limited));
            let cause = if full > waited / 2 { "the receiver was not reading" } else { "the network was in the way" };
            let text = format!(
                "waited {} ms to send: {cause} (no room at the receiver for {} ms, {lost} packets repeated, round trip {} ms)",
                waited.as_millis(),
                full.as_millis(),
                now.tcpi_rtt / 1000
            );
            // Receivers take a moment to get their decoder ready.
            let level = if self.opened.elapsed() < OPENING { log::Level::Info } else { log::Level::Warn };
            log::log!(level, "{text}");
            self.before = now;
        }
        result
    }

    fn write_all(&mut self, header: &[u8], payload: &[u8], end: Instant) -> Result<()> {
        let mut parts = [IoSlice::new(header), IoSlice::new(payload)];
        let mut parts = &mut parts[..];
        IoSlice::advance_slices(&mut parts, 0);
        while !parts.is_empty() {
            if Instant::now() > end {
                bail!("the network is too slow for the picture");
            }
            match self.socket.write_vectored(parts) {
                Ok(0) => return Err(Ended.into()),
                Ok(n) => IoSlice::advance_slices(&mut parts, n),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(self.fate.explain(error)),
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (ours, listener.accept().unwrap().0)
    }

    /// Writes until it fails, as a stream of pictures would.
    fn fail(mut socket: &TcpStream) -> std::io::Error {
        loop {
            if let Err(error) = socket.write_all(&[0; 1000]) {
                return error;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_receiver_that_closes_ended_the_session() {
        let (ours, theirs) = pair();
        let fate = watch(&ours).unwrap();
        drop(theirs);
        assert!(fate.explain(fail(&ours)).is::<Ended>());
    }

    #[test]
    fn a_broken_network_did_not_end_the_session() {
        let (ours, _theirs) = pair();
        let fate = watch(&ours).unwrap();
        // The reader has seen the reason, so writing only finds a closed socket.
        fate.failed.store(true, Ordering::Relaxed);
        ours.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(!fate.explain(fail(&ours)).is::<Ended>());
    }
}
