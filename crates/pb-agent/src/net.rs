//! Network side of the agent: TCP server for the host, UDP discovery beacon.
//! Runs on background threads and talks to the UI thread through a channel.

use std::io::{BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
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
    HostConnected(SocketAddr),
    HostDisconnected,
    Addresses(Vec<Ipv4Addr>),
}

struct Conn {
    id: u64,
    stream: TcpStream,
}

static CONN: Mutex<Option<Conn>> = Mutex::new(None);
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);
/// Latest device info, kept current by the UI thread.
pub static INFO: Mutex<Option<DeviceInfo>> = Mutex::new(None);

/// Send a message to the connected host, if any. Drops the connection on error.
pub fn send(msg: &DeviceMsg) {
    let bytes = msg.encode();
    let mut g = CONN.lock().unwrap();
    if let Some(c) = g.as_mut() {
        if let Err(e) = c.stream.write_all(&bytes) {
            log!("send to host failed: {e}");
            let _ = c.stream.shutdown(std::net::Shutdown::Both);
            *g = None;
        }
    }
}

pub fn host_connected() -> bool {
    CONN.lock().unwrap().is_some()
}

pub fn start(tx: Sender<UiCmd>) {
    let tx2 = tx.clone();
    std::thread::Builder::new().name("pb-listen".into()).spawn(move || listen(tx2)).unwrap();
    std::thread::Builder::new().name("pb-beacon".into()).spawn(move || beacon(tx)).unwrap();
}

fn listen(tx: Sender<UiCmd>) {
    let listener = loop {
        match TcpListener::bind((Ipv4Addr::UNSPECIFIED, TCP_PORT)) {
            Ok(l) => break l,
            Err(e) => {
                log!("bind :{TCP_PORT} failed: {e}; retrying");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };
    log!("listening on :{TCP_PORT}");
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                log!("accept failed: {e}");
                continue;
            }
        };
        let peer = stream.peer_addr().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        log!("host connected from {peer}");
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let Ok(writer) = stream.try_clone() else { continue };
        let id = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
        {
            // A new host replaces the previous one.
            let mut g = CONN.lock().unwrap();
            if let Some(old) = g.take() {
                let _ = old.stream.shutdown(std::net::Shutdown::Both);
            }
            *g = Some(Conn { id, stream: writer });
        }
        if let Some(info) = INFO.lock().unwrap().clone() {
            send(&DeviceMsg::Info(info));
        }
        let _ = tx.send(UiCmd::HostConnected(peer));
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("pb-conn".into())
            .spawn(move || {
                read_loop(stream, &tx);
                let mut g = CONN.lock().unwrap();
                if g.as_ref().is_some_and(|c| c.id == id) {
                    *g = None;
                    drop(g);
                    let _ = tx.send(UiCmd::HostDisconnected);
                }
                log!("host {peer} disconnected");
            })
            .unwrap();
    }
}

fn read_loop(stream: TcpStream, tx: &Sender<UiCmd>) {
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
        if tx.send(cmd).is_err() {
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

fn beacon(tx: Sender<UiCmd>) {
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
            let _ = tx.send(UiCmd::Addresses(addrs.clone()));
            last = addrs;
        }
        if !host_connected() {
            let model = INFO.lock().unwrap().as_ref().map(|i| i.model.clone()).unwrap_or_default();
            let msg = make_beacon(TCP_PORT, &model);
            let mut targets: Vec<Ipv4Addr> = ifs.iter().filter_map(|(_, b)| *b).collect();
            targets.push(Ipv4Addr::BROADCAST);
            targets.sort();
            targets.dedup();
            for t in targets {
                let _ = sock.send_to(&msg, (t, DISCOVERY_PORT));
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}
