//! Finds receivers in the local network.

use crate::airplay::{Control, Info};
use anyhow::{Context, Result, bail};
use mdns_sd::{ServiceDaemon, ServiceEvent, instance_name_unescaped};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

const SERVICE: &str = "_airplay._tcp.local.";
const PORT: u16 = 7000;

#[derive(Clone, Debug)]
pub struct Receiver {
    pub id: String,
    pub name: String,
    pub address: SocketAddr,
}

/// Addresses that need no interface name, the simplest first.
fn best(addresses: impl Iterator<Item = IpAddr>) -> Option<IpAddr> {
    addresses
        .filter(|address| !matches!(address, IpAddr::V6(v6) if v6.is_unicast_link_local()))
        .min_by_key(|address| (address.is_ipv6(), *address))
}

/// Receivers in the network, all of them or up to the first that is `wanted`.
pub fn search(wanted: impl Fn(&Receiver) -> bool) -> Result<Vec<Receiver>> {
    let found = browse(Duration::from_secs(3), &wanted)?;
    // Many access points drop the announcements, and some televisions make none
    // while they are in use.
    if found.is_empty() { Ok(probe(|_| {})) } else { Ok(found) }
}

/// Everything in the network, announced or not. Calls `tell` as soon as one is found,
/// at times twice.
pub fn all(tell: impl Fn(Receiver) + Sync) -> Result<Vec<Receiver>> {
    let (announced, asked) = std::thread::scope(|scope| {
        let asking = scope.spawn(|| probe(&tell));
        let announced = browse(Duration::from_secs(3), |receiver| {
            tell(receiver.clone());
            false
        });
        (announced, asking.join().unwrap_or_default())
    });
    // Without announcements, asking is still worth something.
    let announced = if asked.is_empty() { announced? } else { announced.unwrap_or_default() };
    let by_id = asked.into_iter().chain(announced).map(|receiver| (receiver.id.clone(), receiver));
    Ok(by_id.collect::<BTreeMap<_, _>>().into_values().collect())
}

/// Asks every address near our own.
fn probe(tell: impl Fn(Receiver) + Sync) -> Vec<Receiver> {
    let Some(IpAddr::V4(own)) = own_address() else { return vec![] };
    log::debug!("asking the addresses around {own}");
    let [a, b, c, _] = own.octets();
    let tell = &tell;
    let ask = |last: u8| {
        let address = (IpAddr::from([a, b, c, last]), PORT).into();
        let mut control = Control::connect(address, Duration::from_millis(800)).ok()?;
        control.hurry(Duration::from_secs(2));
        let info = Info::fetch(&mut control).ok()?;
        if !info.shows_screens() || info.device_id.is_empty() {
            return None;
        }
        let receiver = Receiver { id: info.device_id.to_uppercase(), name: info.name, address };
        tell(receiver.clone());
        Some(receiver)
    };
    std::thread::scope(|scope| {
        let asking: Vec<_> = (1..255).map(|last| scope.spawn(move || ask(last))).collect();
        asking.into_iter().filter_map(|thread| thread.join().ok().flatten()).collect()
    })
}

/// Our address in the network that leads outside. Nothing is sent.
fn own_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Listens to what receivers announce.
fn browse(time: Duration, wanted: impl Fn(&Receiver) -> bool) -> Result<Vec<Receiver>> {
    let daemon = ServiceDaemon::new().context("search the network")?;
    let events = daemon.browse(SERVICE).context("search the network")?;
    let end = Instant::now() + time;
    let mut found = BTreeMap::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok(event) = events.recv_timeout(left) else { break };
        let ServiceEvent::ServiceResolved(service) = event else { continue };
        let Some(id) = service.txt_properties.get_property_val_str("deviceid") else { continue };
        let Some(ip) = best(service.addresses.iter().map(|address| address.to_ip_addr())) else { continue };
        let name = instance_name_unescaped(&service.fullname);
        let receiver = Receiver { id: id.to_uppercase(), name, address: (ip, service.port).into() };
        let done = wanted(&receiver);
        found.insert(receiver.id.clone(), receiver);
        if done {
            break;
        }
    }
    let _ = daemon.shutdown();
    Ok(found.into_values().collect())
}

/// Reads the address of a receiver that does not announce itself.
pub fn address(text: &str) -> Option<SocketAddr> {
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some((ip, PORT).into());
    }
    if let Ok(address) = text.parse() {
        return Some(address);
    }
    let host = if text.contains(':') { text.to_owned() } else { format!("{text}:{PORT}") };
    // Receiver names look like host names too, so only take real ones.
    if text.contains('.') { host.to_socket_addrs().ok()?.next() } else { None }
}

/// Asks the receiver itself what it is.
pub fn describe(address: SocketAddr) -> Result<(Control, Info)> {
    let mut control = Control::connect(address, Duration::from_secs(4))?;
    let info = Info::fetch(&mut control)?;
    if info.device_id.is_empty() {
        bail!("the receiver at {address} does not say what it is");
    }
    Ok((control, info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_get_the_usual_port() {
        assert_eq!(address("192.0.2.1"), Some("192.0.2.1:7000".parse().unwrap()));
        assert_eq!(address("192.0.2.1:7001"), Some("192.0.2.1:7001".parse().unwrap()));
        assert_eq!(address("Living room"), None);
    }

    #[test]
    fn link_local_addresses_are_not_used() {
        let all = ["fe80::1", "2001:db8::1", "192.0.2.9"].map(|text| text.parse().unwrap());
        assert_eq!(best(all.into_iter()), Some("192.0.2.9".parse().unwrap()));
        assert_eq!(best(all.into_iter().take(1)), None);
    }
}
