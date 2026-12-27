//! Sound for the receiver: lossless packets over UDP, a clock that says when to
//! play them, and repeats of those that got lost.

use super::clock::{EPOCH, fixed, since_boot};
use super::crypto::{Cipher, counter};
use anyhow::Result;
use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub const RATE: u32 = 44_100;
/// Samples per channel in a packet.
pub const SAMPLES: usize = 352;
/// With a picture, every packet is followed by so many of those before it.
/// Receivers rely on that, and do not ask for what got lost.
pub const COPIES: u16 = 2;
/// Packets kept for repeats, about four seconds.
const HISTORY: usize = 512;
const DATA: u8 = 0x60;
const SYNC: u8 = 0xd4;
const REPEAT_WANTED: u8 = 0xd5;
const REPEATED: u8 = 0xd6;
/// Beyond this, the sound card's clock has jumped rather than drifted.
const JUMP: f64 = 0.05;

/// The samples of one packet, left and right in turn.
#[derive(Clone)]
pub struct Chunk {
    /// Since boot, when the first sample was played on this computer.
    pub time: Duration,
    pub samples: [i16; SAMPLES * 2],
}

/// Wraps samples in an uncompressed ALAC frame.
fn alac(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2 + 8);
    let (mut bits, mut count) = (0u64, 0);
    let mut put = |value: u32, size: u32| {
        bits = bits << size | u64::from(value);
        count += size;
        while count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    };
    put(1, 3); // two channels
    put(0, 16);
    put(0b1001, 4); // with the number of samples, not compressed
    put(samples.len() as u32 / 2, 32);
    for sample in samples {
        put(u32::from(*sample as u16), 16);
    }
    put(7, 3); // the end
    put(0, 7);
    out
}

/// Relates sample numbers to time. The sound card's clock runs at its own pace,
/// and its reports come a little early or late.
#[derive(Default)]
struct Pace {
    /// Time of sample zero, in seconds since boot.
    start: Option<f64>,
}

impl Pace {
    fn at(&self, sample: u64) -> f64 {
        self.start.unwrap_or_default() + sample as f64 / f64::from(RATE)
    }

    /// Takes note of when a sample was played. Returns by how many samples the
    /// count has to move on if the clock has jumped.
    fn note(&mut self, sample: u64, time: f64) -> Option<u64> {
        let Some(start) = self.start else {
            self.start = Some(time - sample as f64 / f64::from(RATE));
            return Some(0);
        };
        let error = time - self.at(sample);
        if error.abs() < JUMP {
            self.start = Some(start + error / 64.0);
            return None;
        }
        let moved = (error.max(0.0) * f64::from(RATE)) as u64;
        self.start = Some(time - (sample + moved) as f64 / f64::from(RATE));
        Some(moved)
    }
}

/// Where the receiver takes sound, and how it is protected.
pub struct Link {
    pub data: UdpSocket,
    pub control: UdpSocket,
    pub data_to: SocketAddr,
    pub control_to: SocketAddr,
    pub key: [u8; 32],
    pub latency: Duration,
    /// Whether the sound goes with a picture. Without one, receivers expect a
    /// slightly different clock.
    pub screen: bool,
    pub source: u32,
}

/// How the last seconds went, for the log.
struct Report {
    since: Instant,
    packets: u32,
    wanted: u32,
    gone: u32,
    jumps: u32,
    oldest: Duration,
}

impl Report {
    const EVERY: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self { since: Instant::now(), packets: 0, wanted: 0, gone: 0, jumps: 0, oldest: Duration::ZERO }
    }

    fn finish(&mut self) {
        let Self { packets, wanted, gone, jumps, oldest, .. } = self;
        let oldest = oldest.as_millis();
        log::info!(
            "sound: {packets} packets, {wanted} asked for again, {gone} of them gone, {jumps} jumps, oldest {oldest} ms"
        );
        *self = Self::new();
    }
}

pub struct Sound {
    link: Link,
    cipher: Cipher,
    sequence: u16,
    /// Number of the next sample. The receiver sees its lower 32 bits.
    sample: u64,
    sent: u64,
    history: Vec<(u16, Vec<u8>)>,
    pace: Pace,
    report: Report,
    pub repeated: u64,
}

impl Sound {
    pub fn new(link: Link) -> Result<Self> {
        link.control.set_nonblocking(true)?;
        let cipher = Cipher::new(&link.key);
        Ok(Self {
            link,
            cipher,
            sequence: 1,
            sample: SAMPLES as u64,
            sent: 0,
            history: vec![Default::default(); HISTORY],
            pace: Pace::default(),
            report: Report::new(),
            repeated: 0,
        })
    }

    /// Sends sound until its source is gone or `stop` says so.
    pub fn play(&mut self, source: &Receiver<Chunk>, stop: impl Fn() -> bool) {
        // What has waited here is old already.
        while source.try_recv().is_ok() {}
        self.pace = Pace::default();
        self.report = Report::new();
        let mut told = Instant::now();
        while !stop() {
            match source.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => {
                    if let Some(moved) = self.pace.note(self.sample, chunk.time.as_secs_f64()) {
                        self.sample += moved;
                        self.report.jumps += 1;
                        self.tell(true);
                        told = Instant::now();
                    }
                    self.report.packets += 1;
                    self.report.oldest = self.report.oldest.max(since_boot().saturating_sub(chunk.time));
                    self.send(&chunk.samples);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if told.elapsed() >= Duration::from_secs(1) {
                told = Instant::now();
                self.tell(false);
            }
            self.repeat();
            if self.report.since.elapsed() >= Report::EVERY {
                self.report.finish();
            }
        }
    }

    fn send(&mut self, samples: &[i16]) {
        let mut packet = vec![0x80, DATA];
        if !self.link.screen && self.sent == 0 {
            packet[1] |= 0x80;
        }
        packet.extend(self.sequence.to_be_bytes());
        packet.extend((self.sample as u32).to_be_bytes());
        packet.extend(self.link.source.to_be_bytes());
        let sealed = self.cipher.seal(counter(self.sent), &alac(samples), &packet[4..12]);
        packet.extend(sealed);
        packet.extend(self.sent.to_le_bytes());
        // A full buffer loses the packet like the network might, and the
        // receiver asks for it again.
        let _ = self.link.data.send_to(&packet, self.link.data_to);
        self.history[usize::from(self.sequence) % HISTORY] = (self.sequence, packet);
        for back in 1..=if self.link.screen { COPIES } else { 0 } {
            let sequence = self.sequence.wrapping_sub(back);
            let (known, packet) = &self.history[usize::from(sequence) % HISTORY];
            if *known == sequence && !packet.is_empty() {
                let _ = self.link.data.send_to(packet, self.link.data_to);
            }
        }
        self.sequence = self.sequence.wrapping_add(1);
        self.sample += (samples.len() / 2) as u64;
        self.sent += 1;
    }

    /// Tells the receiver which sample belongs to the present.
    fn tell(&self, first: bool) {
        let now = since_boot();
        let elapsed = now.as_secs_f64() - self.pace.start.unwrap_or_default();
        let sample = (elapsed * f64::from(RATE)) as i64 as u32;
        let late = sample.wrapping_sub((self.link.latency.as_secs_f64() * f64::from(RATE)) as u32);
        let mut packet = vec![if first { 0x90 } else { 0x80 }, SYNC, 0, if self.link.screen { 4 } else { 7 }];
        packet.extend(late.to_be_bytes());
        packet.extend((EPOCH + fixed(now)).to_be_bytes());
        packet.extend(if self.link.screen { sample } else { late }.to_be_bytes());
        let _ = self.link.control.send_to(&packet, self.link.control_to);
    }

    /// Sends again what the receiver has missed.
    fn repeat(&mut self) {
        let mut request = [0; 64];
        while let Ok((size, from)) = self.link.control.recv_from(&mut request) {
            if from.ip().to_canonical() != self.link.control_to.ip().to_canonical()
                || size != 8
                || request[1] != REPEAT_WANTED
            {
                continue;
            }
            let number = |at: usize| u16::from_be_bytes([request[at], request[at + 1]]);
            log::debug!("the receiver has missed {} packets from {}, now at {}", number(6), number(4), self.sequence);
            self.report.wanted += u32::from(number(6));
            for missing in (0..number(6).min(HISTORY as u16)).map(|n| number(4).wrapping_add(n)) {
                let mut reply = vec![0x80, REPEATED, request[2], request[3]];
                let (known, packet) = &self.history[usize::from(missing) % HISTORY];
                if *known != missing || packet.is_empty() {
                    self.report.gone += 1;
                    // Asking again would be of no use.
                    reply.extend(missing.to_be_bytes());
                    reply.extend([0; 2]);
                    let _ = self.link.control.send_to(&reply, from);
                    break;
                }
                reply.extend(packet);
                let _ = self.link.control.send_to(&reply, from);
                self.repeated += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_hold_the_samples_in_order() {
        let frame = alac(&[1, -2, 3, 4]);
        // 23 bits come before the number of samples, so everything is shifted by one.
        let all = frame.iter().fold(String::new(), |all, byte| all + &format!("{byte:08b}"));
        assert_eq!(&all[..23], "00100000000000000001001");
        assert_eq!(u32::from_str_radix(&all[23..55], 2).unwrap(), 2);
        let sample = |n: usize| u16::from_str_radix(&all[55 + n * 16..71 + n * 16], 2).unwrap() as i16;
        assert_eq!([0, 1, 2, 3].map(sample), [1, -2, 3, 4]);
        assert_eq!(&all[119..122], "111");
    }

    #[test]
    fn a_whole_packet_fits_the_network() {
        assert!(12 + alac(&[0; SAMPLES * 2]).len() + 16 + 8 <= 1472);
    }

    #[test]
    fn the_pace_follows_drift_but_not_jitter() {
        let mut pace = Pace::default();
        assert_eq!(pace.note(0, 100.0), Some(0));
        // A sound card that is 100 ppm slow, with reports up to 3 ms late.
        for n in 1..20_000u64 {
            let sample = n * SAMPLES as u64;
            let time = 100.0 + sample as f64 / f64::from(RATE) * 1.0001;
            assert_eq!(pace.note(sample, time + (n % 4) as f64 * 0.001), None);
            assert!((pace.at(sample) - time - 0.0015).abs() < 0.0015, "{n}");
        }
    }

    #[test]
    fn a_pause_moves_the_count() {
        let mut pace = Pace::default();
        pace.note(0, 5.0);
        assert_eq!(pace.note(0, 7.0), Some(88_200));
        assert!((pace.at(88_200) - 7.0).abs() < 1e-9);
        assert_eq!(pace.note(88_200, 6.0), Some(0));
        assert!((pace.at(88_200) - 6.0).abs() < 1e-9);
    }

    /// A sender, and the sockets of its receiver.
    fn pair(screen: bool) -> (Sound, UdpSocket, UdpSocket) {
        let socket = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (data, control) = (socket(), socket());
        for socket in [&data, &control] {
            socket.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        }
        let link = Link {
            data: socket(),
            control: socket(),
            data_to: data.local_addr().unwrap(),
            control_to: control.local_addr().unwrap(),
            key: [7; 32],
            latency: Duration::from_millis(100),
            screen,
            source: 0,
        };
        (Sound::new(link).unwrap(), data, control)
    }

    #[test]
    fn copies_follow_only_with_a_picture() {
        for (screen, expected) in [(true, vec![1, 2, 1, 3, 2, 1, 4, 3, 2]), (false, vec![1, 2, 3, 4])] {
            let (mut sound, data, _control) = pair(screen);
            (0..4).for_each(|n| sound.send(&[n; SAMPLES * 2]));
            let mut packet = [0; 2000];
            let mut packets = std::collections::HashMap::new();
            let mut order = vec![];
            while let Ok((size, _)) = data.recv_from(&mut packet) {
                order.push(packet[3]);
                let first = packets.entry(packet[3]).or_insert_with(|| packet[..size].to_vec());
                assert_eq!(*first, packet[..size]);
            }
            assert_eq!(order, expected);
        }
    }

    #[test]
    fn lost_packets_are_sent_again() {
        let (mut sound, data, control) = pair(true);
        let sender = sound.link.control.local_addr().unwrap();
        sound.send(&[5; SAMPLES * 2]);
        let mut original = [0; 2000];
        let (size, _) = data.recv_from(&mut original).unwrap();
        for (first, expected) in [(1u8, size + 4), (9, 8)] {
            control.send_to(&[0x80, REPEAT_WANTED, 0, 3, 0, first, 0, 1], sender).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            sound.repeat();
            let mut reply = [0; 2000];
            let (got, _) = control.recv_from(&mut reply).unwrap();
            assert_eq!((got, &reply[..4]), (expected, &[0x80, REPEATED, 0, 3][..]));
            if first == 1 {
                assert_eq!(reply[4..got], original[..size]);
            }
        }
    }
}
