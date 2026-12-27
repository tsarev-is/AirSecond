//! The clock shared with the receiver: seconds since boot in 32.32 fixed point.

use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Timing packets count from 1900 while pictures count from boot.
pub const EPOCH: u64 = 2_208_988_800 << 32;
const REQUEST: [u8; 2] = [0x80, 0xd2];
const REPLY: [u8; 2] = [0x80, 0xd3];

pub fn since_boot() -> Duration {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `now` is a valid timespec for the call to fill in.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

pub fn fixed(time: Duration) -> u64 {
    (time.as_secs() << 32) | ((u64::from(time.subsec_nanos()) << 32) / 1_000_000_000)
}

pub fn any(like: IpAddr) -> SocketAddr {
    match like {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    }
}

/// Answers the receiver's timing requests until dropped.
pub struct TimeServer {
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
}

impl TimeServer {
    pub fn start(receiver: IpAddr) -> Result<Self> {
        let socket = UdpSocket::bind(any(receiver))?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (server, stopped) = (socket.try_clone()?, stop.clone());
        std::thread::Builder::new().name("timing".into()).spawn(move || {
            let mut packet = [0; 128];
            while !stopped.load(Ordering::Relaxed) {
                let Ok((size, from)) = server.recv_from(&mut packet) else { continue };
                if from.ip().to_canonical() != receiver.to_canonical() {
                    continue;
                }
                if let Some(reply) = answer(&packet[..size], EPOCH + fixed(since_boot())) {
                    let _ = server.send_to(&reply, from);
                }
            }
        })?;
        Ok(Self { socket, stop })
    }

    pub fn port(&self) -> Result<u16> {
        Ok(self.socket.local_addr()?.port())
    }

    /// Starts the exchange with receivers that wait for the sender.
    pub fn probe(&self, receiver: SocketAddr) {
        for number in 1..=3u8 {
            let mut packet = [0; 32];
            packet[..2].copy_from_slice(&REQUEST);
            packet[3] = number;
            packet[24..].copy_from_slice(&(EPOCH + fixed(since_boot())).to_be_bytes());
            let _ = self.socket.send_to(&packet, receiver);
        }
    }
}

impl Drop for TimeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn answer(packet: &[u8], now: u64) -> Option<[u8; 32]> {
    let mut reply: [u8; 32] = packet.get(..32)?.try_into().ok()?;
    if reply[..2] != REQUEST {
        return None;
    }
    reply[..2].copy_from_slice(&REPLY);
    reply.copy_within(24..32, 8);
    reply[16..24].copy_from_slice(&now.to_be_bytes());
    reply[24..32].copy_from_slice(&now.to_be_bytes());
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_point_keeps_the_fraction() {
        assert_eq!(fixed(Duration::from_millis(2500)), 2 << 32 | 1 << 31);
    }

    #[test]
    fn replies_echo_the_request_time_and_ignore_replies() {
        let mut request = [0; 32];
        request[..2].copy_from_slice(&REQUEST);
        request[24..].copy_from_slice(&77u64.to_be_bytes());
        let reply = answer(&request, 5).unwrap();
        assert_eq!(reply[..2], REPLY);
        assert_eq!(reply[8..16], 77u64.to_be_bytes());
        assert_eq!(reply[24..], 5u64.to_be_bytes());
        assert!(answer(&reply, 5).is_none());
        assert!(answer(&[0x80, 0xd2], 5).is_none());
    }
}
