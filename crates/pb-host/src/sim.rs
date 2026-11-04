//! A fake agent that speaks the device protocol, for testing without hardware.
//! Received frames are composited into an in-memory screen and (optionally)
//! written to `<out>/screen.png` after each refresh.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use image::{GrayImage, Luma};
use pb_protocol::{
    make_beacon, parse_header, unpack, DeviceInfo, DeviceMsg, HostMsg, Update, DISCOVERY_PORT,
    HEADER_LEN,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

#[derive(Debug, Clone)]
pub struct SimConfig {
    pub bind: SocketAddr,
    pub width: u16,
    pub height: u16,
    pub out: Option<PathBuf>,
    pub beacon: bool,
}

struct Screen {
    img: GrayImage,
    orientation: u8,
}

pub async fn run(cfg: SimConfig) -> Result<()> {
    let listener = TcpListener::bind(cfg.bind).await?;
    let local = listener.local_addr()?;
    tracing::info!("simulated PocketBook {}x{} listening on {local}", cfg.width, cfg.height);
    if let Some(dir) = &cfg.out {
        std::fs::create_dir_all(dir)?;
    }
    let screen = Arc::new(Mutex::new(Screen {
        img: GrayImage::from_pixel(cfg.width as u32, cfg.height as u32, Luma([255])),
        orientation: 0,
    }));

    if cfg.beacon {
        let port = local.port();
        tokio::spawn(async move {
            let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else { return };
            let _ = sock.set_broadcast(true);
            let msg = make_beacon(port, "SIM-PB970");
            loop {
                let _ = sock.send_to(&msg, (Ipv4Addr::LOCALHOST, DISCOVERY_PORT)).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }

    loop {
        let (stream, peer) = listener.accept().await?;
        tracing::info!("sim: host connected from {peer}");
        let screen = screen.clone();
        let cfg = cfg.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(stream, screen, &cfg).await {
                tracing::info!("sim: connection ended: {e}");
            }
        });
    }
}

fn info(s: &Screen) -> DeviceMsg {
    let (w, h) = s.img.dimensions();
    DeviceMsg::Info(DeviceInfo {
        width: w as u16,
        height: h as u16,
        dpi: 150,
        depth: 8,
        orientation: s.orientation,
        battery: 100,
        model: "SIM-PB970".into(),
        firmware: "sim".into(),
        agent_version: env!("CARGO_PKG_VERSION").into(),
    })
}

async fn handle(mut stream: TcpStream, screen: Arc<Mutex<Screen>>, cfg: &SimConfig) -> Result<()> {
    stream.set_nodelay(true)?;
    let first = info(&screen.lock().unwrap()).encode();
    stream.write_all(&first).await?;
    loop {
        let mut h = [0u8; HEADER_LEN];
        stream.read_exact(&mut h).await?;
        let (ty, len) = parse_header(&h)?;
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await?;
        let msg = HostMsg::decode(ty, &payload)?;
        let mut reply = Vec::new();
        let mut save = false;
        match msg {
            HostMsg::Frame(f) => {
                let t0 = Instant::now();
                let gray = unpack(f.format, f.w as usize, f.h as usize, &f.data);
                let region = GrayImage::from_raw(f.w as u32, f.h as u32, gray).expect("size");
                {
                    let mut s = screen.lock().unwrap();
                    image::imageops::replace(&mut s.img, &region, f.x as i64, f.y as i64);
                }
                save = f.update != Update::None;
                tracing::info!(
                    "sim: frame #{} {}x{}+{}+{} {:?} {:?}",
                    f.id, f.w, f.h, f.x, f.y, f.format, f.update
                );
                reply.push(DeviceMsg::Ack { id: f.id, millis: t0.elapsed().as_millis() as u32 });
            }
            HostMsg::Clear { .. } => {
                let mut s = screen.lock().unwrap();
                let (w, h) = s.img.dimensions();
                s.img = GrayImage::from_pixel(w, h, Luma([255]));
                save = true;
                tracing::info!("sim: clear");
            }
            HostMsg::Refresh { update } => tracing::info!("sim: refresh {update:?}"),
            HostMsg::Ping { nonce } => reply.push(DeviceMsg::Pong { nonce }),
            HostMsg::SetOrientation { orientation } => {
                let mut s = screen.lock().unwrap();
                let (w, h) = s.img.dimensions();
                let landscape = |o: u8| o == 1 || o == 2;
                let (nw, nh) = if landscape(orientation) != landscape(s.orientation) { (h, w) } else { (w, h) };
                s.orientation = orientation;
                s.img = GrayImage::from_pixel(nw, nh, Luma([255]));
                reply.push(info(&s));
                save = true;
            }
            HostMsg::GetInfo => reply.push(info(&screen.lock().unwrap())),
            HostMsg::Quit => {
                tracing::info!("sim: quit requested (ignored, closing connection)");
                return Ok(());
            }
        }
        if save {
            if let Some(dir) = &cfg.out {
                let img = screen.lock().unwrap().img.clone();
                let path = dir.join("screen.png");
                tokio::task::spawn_blocking(move || img.save(path)).await??;
            }
        }
        for m in reply {
            stream.write_all(&m.encode()).await?;
        }
    }
}
