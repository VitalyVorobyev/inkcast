//! Find agents by listening for their UDP broadcast beacons.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use pb_protocol::{parse_beacon, DISCOVERY_PORT, TCP_PORT};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

#[derive(Debug, Clone)]
pub struct Found {
    pub addr: SocketAddr,
    pub model: String,
}

fn beacon_socket() -> Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT).into())
        .with_context(|| format!("binding UDP port {DISCOVERY_PORT} for discovery"))?;
    Ok(UdpSocket::from_std(s.into())?)
}

/// Listen for beacons for `timeout`, returning every agent seen.
/// Returns early once one device is found if `first_only` is set.
pub async fn discover(timeout: Duration, first_only: bool) -> Result<Vec<Found>> {
    let sock = beacon_socket()?;
    let mut found = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 512];
    loop {
        let res = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await;
        let Ok(res) = res else { break };
        let (n, from) = res?;
        if let Some((port, model)) = parse_beacon(&buf[..n]) {
            let addr = SocketAddr::new(from.ip(), port);
            if found.insert(addr, model).is_none() && first_only {
                break;
            }
        }
    }
    Ok(found.into_iter().map(|(addr, model)| Found { addr, model }).collect())
}

/// Resolve a device address: explicit `host[:port]`, or discovery.
pub async fn resolve(device: Option<&str>, timeout: Duration) -> Result<SocketAddr> {
    if let Some(d) = device.filter(|d| !d.is_empty()) {
        return parse_addr(d);
    }
    tracing::info!("looking for a PocketBook agent on the network…");
    match discover(timeout, true).await?.into_iter().next() {
        Some(f) => {
            tracing::info!("found {} at {}", f.model, f.addr);
            Ok(f.addr)
        }
        None => bail!(
            "no PocketBook agent found within {timeout:?}. Is pbscreen running on the device \
             and on the same network? You can also pass --device <ip>"
        ),
    }
}

pub fn parse_addr(s: &str) -> Result<SocketAddr> {
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }
    if let Ok(ip) = s.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, TCP_PORT));
    }
    use std::net::ToSocketAddrs;
    let with_port = if s.contains(':') { s.to_string() } else { format!("{s}:{TCP_PORT}") };
    with_port
        .to_socket_addrs()
        .with_context(|| format!("resolving {s}"))?
        .next()
        .with_context(|| format!("no address for {s}"))
}
