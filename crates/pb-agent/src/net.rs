//! Network side of the agent: TCP server for the host, UDP discovery beacon.
//! Runs on background threads and talks to the UI thread through a channel.

use std::io::{self, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pb_protocol::{make_beacon, unpack, DeviceInfo, DeviceMsg, HostMsg, Update, DISCOVERY_PORT, TCP_PORT};

use crate::log;

/// Work for the UI thread.
pub enum UiCmd {
    /// Gray8 pixels for a rectangle.
    Blit { id: u32, x: i32, y: i32, w: i32, h: i32, update: Update, gray: Vec<u8>, t0: Instant },
    Clear(Update),
    Refresh(Update),
    SetOrientation(u8),
    Ping(u32),
    SendInfo,
    Quit,
}

pub enum UiEvent {
    Command { connection: u64, cmd: UiCmd },
    Addresses(Vec<Ipv4Addr>),
}

struct Conn {
    id: u64,
    peer: SocketAddr,
    stream: TcpStream,
}

static CONN: Mutex<Option<Conn>> = Mutex::new(None);
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);
/// Latest device info, kept current by the UI thread.
pub static INFO: Mutex<Option<DeviceInfo>> = Mutex::new(None);

/// Send a message to the connected host, if any. Drops the connection on error.
pub fn send(msg: &DeviceMsg) {
    send_to(None, msg);
}

/// Scope replies to the connection whose command triggered them.
pub fn send_to(connection: Option<u64>, msg: &DeviceMsg) {
    let bytes = msg.encode();
    let mut g = CONN.lock().unwrap();
    if let Some(c) = g.as_mut() {
        if connection.is_some_and(|id| id != c.id) {
            return;
        }
        if let Err(e) = c.stream.write_all(&bytes) {
            log!("send to host failed: {e}");
            let _ = c.stream.shutdown(std::net::Shutdown::Both);
            *g = None;
        }
    }
}

pub fn current_connection() -> Option<(u64, SocketAddr)> {
    CONN.lock().unwrap().as_ref().map(|c| (c.id, c.peer))
}

fn configured_host(path: &Path) -> io::Result<Option<Ipv4Addr>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let ip = text.trim().parse::<Ipv4Addr>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "expected one host IPv4 address"))?;
            if ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a unicast host IP"));
            }
            Ok(Some(ip))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn start(tx: Sender<UiEvent>) {
    let path = crate::log::log_path().with_file_name("pbscreen-host.txt");
    let host = match configured_host(&path) {
        Ok(host) => host,
        Err(e) => {
            log!("network listener disabled: {}: {e}", path.display());
            return;
        }
    };
    let tx2 = tx.clone();
    std::thread::Builder::new().name("pb-listen".into()).spawn(move || listen(tx2, host)).unwrap();
    std::thread::Builder::new().name("pb-beacon".into()).spawn(move || beacon(tx, host)).unwrap();
}

fn listen(tx: Sender<UiEvent>, host: Option<Ipv4Addr>) {
    let listener = loop {
        match TcpListener::bind((Ipv4Addr::UNSPECIFIED, TCP_PORT)) {
            Ok(l) => break l,
            Err(e) => {
                log!("bind :{TCP_PORT} failed: {e}; retrying");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };
    match host {
        Some(ip) => log!("listening on :{TCP_PORT} for host {ip}"),
        None => log!("listening on :{TCP_PORT} without a configured host IP"),
    }
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                log!("accept failed: {e}");
                continue;
            }
        };
        let Ok(peer) = stream.peer_addr() else { continue };
        if host.is_some_and(|ip| peer.ip() != ip) {
            log!("rejected host {peer}: does not match configured host IP");
            continue;
        }
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let Ok(writer) = stream.try_clone() else { continue };
        let id = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
        {
            let mut g = CONN.lock().unwrap();
            if g.as_ref().is_some_and(|c| c.peer.ip() != peer.ip()) {
                log!("rejected host {peer}: another host is connected");
                continue;
            }
            // A reconnect from the same host can replace a half-open connection.
            if let Some(old) = g.take() {
                let _ = old.stream.shutdown(std::net::Shutdown::Both);
            }
            *g = Some(Conn { id, peer, stream: writer });
        }
        log!("host connected from {peer}");
        let info = INFO.lock().unwrap().clone();
        if let Some(info) = info {
            send_to(Some(id), &DeviceMsg::Info(info));
        }
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("pb-conn".into())
            .spawn(move || {
                read_loop(stream, id, &tx);
                let mut g = CONN.lock().unwrap();
                if g.as_ref().is_some_and(|c| c.id == id) {
                    *g = None;
                }
                drop(g);
                log!("host {peer} disconnected");
            })
            .unwrap();
    }
}

fn read_loop(stream: TcpStream, connection: u64, tx: &Sender<UiEvent>) {
    let mut rd = BufReader::with_capacity(256 << 10, stream);
    loop {
        let msg = match HostMsg::read_from(&mut rd) {
            Ok(m) => m,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                    log!("read from host: {e}");
                }
                return;
            }
        };
        let cmd = match msg {
            HostMsg::Frame(f) => {
                let t0 = Instant::now();
                let gray = unpack(f.format, f.w as usize, f.h as usize, &f.data);
                UiCmd::Blit {
                    id: f.id,
                    x: f.x as i32,
                    y: f.y as i32,
                    w: f.w as i32,
                    h: f.h as i32,
                    update: f.update,
                    gray,
                    t0,
                }
            }
            HostMsg::Clear { update } => UiCmd::Clear(update),
            HostMsg::Refresh { update } => UiCmd::Refresh(update),
            HostMsg::Ping { nonce } => UiCmd::Ping(nonce),
            HostMsg::SetOrientation { orientation } => UiCmd::SetOrientation(orientation),
            HostMsg::GetInfo => UiCmd::SendInfo,
            HostMsg::Quit => UiCmd::Quit,
        };
        if tx.send(UiEvent::Command { connection, cmd }).is_err() {
            return;
        }
    }
}

/// IPv4 interfaces that are up and not loopback: `(addr, broadcast)`.
pub fn interfaces() -> Vec<(Ipv4Addr, Option<Ipv4Addr>)> {
    let mut out = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            cur = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET {
                continue;
            }
            let flags = ifa.ifa_flags;
            if flags & libc::IFF_UP as u32 == 0 || flags & libc::IFF_LOOPBACK as u32 != 0 {
                continue;
            }
            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
            let addr = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            #[cfg(target_os = "linux")]
            let bcast_ptr = ifa.ifa_ifu;
            #[cfg(not(target_os = "linux"))]
            let bcast_ptr = ifa.ifa_dstaddr;
            let bcast = if flags & libc::IFF_BROADCAST as u32 != 0 && !bcast_ptr.is_null() {
                let b = &*(bcast_ptr as *const libc::sockaddr_in);
                Some(Ipv4Addr::from(u32::from_be(b.sin_addr.s_addr)))
            } else {
                None
            };
            out.push((addr, bcast));
        }
        libc::freeifaddrs(ifap);
    }
    out.sort();
    out.dedup();
    out
}

fn beacon(tx: Sender<UiEvent>, host: Option<Ipv4Addr>) {
    let sock = loop {
        match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
            Ok(s) => break s,
            Err(e) => {
                log!("beacon socket: {e}");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };
    let _ = sock.set_broadcast(true);
    let mut last: Vec<Ipv4Addr> = Vec::new();
    loop {
        let ifs = interfaces();
        let addrs: Vec<Ipv4Addr> = ifs.iter().map(|(a, _)| *a).collect();
        if addrs != last {
            log!("addresses: {addrs:?}");
            let _ = tx.send(UiEvent::Addresses(addrs.clone()));
            last = addrs;
        }
        if current_connection().is_none() {
            let model = INFO.lock().unwrap().as_ref().map(|i| i.model.clone()).unwrap_or_default();
            let msg = make_beacon(TCP_PORT, &model);
            if let Some(ip) = host {
                let _ = sock.send_to(&msg, (ip, DISCOVERY_PORT));
            } else {
                let mut targets: Vec<Ipv4Addr> = ifs.iter().filter_map(|(_, b)| *b).collect();
                targets.push(Ipv4Addr::BROADCAST);
                targets.sort();
                targets.dedup();
                for t in targets {
                    let _ = sock.send_to(&msg, (t, DISCOVERY_PORT));
                }
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_reply_from_an_old_connection_is_not_sent_to_its_replacement() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut host = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        *CONN.lock().unwrap() = Some(Conn { id: 2, peer, stream });

        send_to(Some(1), &DeviceMsg::Pong { nonce: 10 });
        send_to(Some(2), &DeviceMsg::Pong { nonce: 20 });
        let mut reply = vec![0; DeviceMsg::Pong { nonce: 20 }.encode().len()];
        host.read_exact(&mut reply).unwrap();
        *CONN.lock().unwrap() = None;
        assert!(matches!(DeviceMsg::read_from(&mut reply.as_slice()), Ok(DeviceMsg::Pong { nonce: 20 })));
    }
}
