//! Async client for the on-device agent.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use image::{DynamicImage, GrayImage, Luma};
use pb_protocol::{
    parse_header, DeviceInfo, DeviceMsg, Frame, HostMsg, KeyKind, PixelFormat, TouchKind, Update,
    HEADER_LEN,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, watch};

use crate::render::{self, format_for_levels, RenderOpts};

/// Events emitted by a connected device (plus host-side draw notifications).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DeviceEvent {
    Info(InfoJson),
    Touch { kind: &'static str, x: i16, y: i16 },
    Key { kind: &'static str, code: u16 },
    Ack { id: u32, millis: u32 },
    Log { text: String },
    /// The host sent pixels for this rectangle; the mirror changed.
    Drawn { x: u32, y: u32, w: u32, h: u32 },
    Pong { nonce: u32 },
    Disconnected,
}

#[derive(Debug, Clone, Serialize)]
pub struct InfoJson {
    pub width: u16,
    pub height: u16,
    pub dpi: u16,
    pub depth: u8,
    pub orientation: u8,
    pub battery: Option<u8>,
    pub model: String,
    pub firmware: String,
    pub agent_version: String,
}

impl From<&DeviceInfo> for InfoJson {
    fn from(i: &DeviceInfo) -> Self {
        Self {
            width: i.width,
            height: i.height,
            dpi: i.dpi,
            depth: i.depth,
            orientation: i.orientation,
            battery: (i.battery <= 100).then_some(i.battery),
            model: i.model.clone(),
            firmware: i.firmware.clone(),
            agent_version: i.agent_version.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    /// Full flashing refresh (clean, no ghosting).
    Full,
    /// Non-flashing high-quality refresh of the changed area.
    #[default]
    Partial,
    /// Fast grayscale refresh.
    Fast,
    /// Fastest black & white refresh.
    A2,
    /// Write only, no panel refresh.
    None,
}

impl From<UpdateMode> for Update {
    fn from(m: UpdateMode) -> Self {
        match m {
            UpdateMode::Full => Update::Full,
            UpdateMode::Partial => Update::Partial,
            UpdateMode::Fast => Update::Fast,
            UpdateMode::A2 => Update::A2,
            UpdateMode::None => Update::None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ShowOpts {
    #[serde(flatten)]
    pub render: RenderOpts,
    pub update: UpdateMode,
    /// Send the whole screen instead of only the changed rectangle.
    pub no_diff: bool,
}

struct Inner {
    addr: SocketAddr,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    info: watch::Receiver<Option<DeviceInfo>>,
    events: broadcast::Sender<DeviceEvent>,
    mirror: Mutex<GrayImage>,
    next_id: AtomicU32,
    alive: watch::Receiver<bool>,
}

/// Handle to a connected PocketBook agent. Cheap to clone.
#[derive(Clone)]
pub struct PocketBook {
    inner: Arc<Inner>,
}

const ACK_TIMEOUT: Duration = Duration::from_secs(30);

impl PocketBook {
    /// Connect to an agent at `addr` and wait for its [`DeviceInfo`].
    pub async fn connect(addr: SocketAddr) -> Result<Self> {
        let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .map_err(|_| anyhow!("timed out connecting to {addr}"))?
            .with_context(|| format!("connecting to {addr}"))?;
        stream.set_nodelay(true)?;
        let (mut rd, mut wr) = stream.into_split();

        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (info_tx, info_rx) = watch::channel(None);
        let (alive_tx, alive_rx) = watch::channel(true);
        let (events, _) = broadcast::channel(1024);

        let alive_w = alive_tx.clone();
        tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                if let Err(e) = wr.write_all(&bytes).await {
                    tracing::warn!("write to device failed: {e}");
                    break;
                }
            }
            let _ = alive_w.send(false);
        });

        let inner = Arc::new(Inner {
            addr,
            tx,
            info: info_rx,
            events: events.clone(),
            mirror: Mutex::new(GrayImage::from_pixel(1, 1, Luma([255]))),
            next_id: AtomicU32::new(1),
            alive: alive_rx,
        });

        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            let res: Result<()> = async {
                loop {
                    let mut h = [0u8; HEADER_LEN];
                    rd.read_exact(&mut h).await?;
                    let (ty, len) = parse_header(&h)?;
                    let mut payload = vec![0u8; len];
                    rd.read_exact(&mut payload).await?;
                    let msg = match DeviceMsg::decode(ty, &payload) {
                        Ok(m) => m,
                        Err(e) => {
                            tracing::warn!("ignoring bad device message: {e}");
                            continue;
                        }
                    };
                    let ev = match msg {
                        DeviceMsg::Info(i) => {
                            if let Some(inner) = weak.upgrade() {
                                let mut m = inner.mirror.lock().unwrap();
                                if m.dimensions() != (i.width as u32, i.height as u32) {
                                    *m = GrayImage::from_pixel(i.width as u32, i.height as u32, Luma([255]));
                                }
                            }
                            let ev = DeviceEvent::Info(InfoJson::from(&i));
                            let _ = info_tx.send(Some(i));
                            ev
                        }
                        DeviceMsg::Touch { kind, x, y } => DeviceEvent::Touch { kind: touch_name(kind), x, y },
                        DeviceMsg::Key { kind, code } => DeviceEvent::Key { kind: key_name(kind), code },
                        DeviceMsg::Ack { id, millis } => DeviceEvent::Ack { id, millis },
                        DeviceMsg::Pong { nonce } => DeviceEvent::Pong { nonce },
                        DeviceMsg::Log { text } => {
                            tracing::info!("device: {text}");
                            DeviceEvent::Log { text }
                        }
                    };
                    let _ = events.send(ev);
                }
            }
            .await;
            if let Err(e) = res {
                tracing::info!("device connection closed: {e}");
            }
            let _ = alive_tx.send(false);
            let _ = events.send(DeviceEvent::Disconnected);
        });

        let pb = PocketBook { inner };
        pb.send(HostMsg::GetInfo)?;
        let mut info = pb.inner.info.clone();
        tokio::time::timeout(Duration::from_secs(5), info.wait_for(|i| i.is_some()))
            .await
            .map_err(|_| anyhow!("device at {addr} did not report its info"))?
            .map_err(|_| anyhow!("device at {addr} disconnected"))?;
        Ok(pb)
    }

    pub fn addr(&self) -> SocketAddr {
        self.inner.addr
    }

    pub fn info(&self) -> DeviceInfo {
        self.inner.info.borrow().clone().unwrap_or_default()
    }

    /// Logical screen size `(width, height)`.
    pub fn size(&self) -> (u32, u32) {
        let i = self.info();
        (i.width as u32, i.height as u32)
    }

    pub fn is_alive(&self) -> bool {
        *self.inner.alive.borrow()
    }

    /// Resolves when the connection is closed.
    pub async fn closed(&self) {
        let mut a = self.inner.alive.clone();
        let _ = a.wait_for(|alive| !alive).await;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DeviceEvent> {
        self.inner.events.subscribe()
    }

    /// Copy of what the host believes is on the screen.
    pub fn mirror(&self) -> GrayImage {
        self.inner.mirror.lock().unwrap().clone()
    }

    fn send(&self, msg: HostMsg) -> Result<()> {
        if !self.is_alive() {
            bail!("device disconnected");
        }
        self.inner.tx.send(msg.encode()).map_err(|_| anyhow!("device disconnected"))
    }

    async fn wait_ack(&self, mut sub: broadcast::Receiver<DeviceEvent>, id: u32) -> Result<u32> {
        let fut = async {
            loop {
                match sub.recv().await {
                    Ok(DeviceEvent::Ack { id: got, millis }) if got >= id => return Ok(millis),
                    Ok(DeviceEvent::Disconnected) => bail!("device disconnected"),
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => bail!("device disconnected"),
                }
            }
        };
        tokio::time::timeout(ACK_TIMEOUT, fut).await.map_err(|_| anyhow!("device did not acknowledge frame"))?
    }

    /// Render `img` for the screen, send it, and wait until it is drawn.
    /// Returns the rendered (quantized) image.
    pub async fn show_image(&self, img: &DynamicImage, opts: &ShowOpts) -> Result<GrayImage> {
        let (w, h) = self.size();
        let rendered = render::render(img, w, h, &opts.render);
        self.show_screen(&rendered, opts.render.levels(), opts.update, opts.no_diff).await?;
        Ok(rendered)
    }

    /// Show an already rendered full-screen image.
    pub async fn show_screen(&self, screen: &GrayImage, levels: u8, update: UpdateMode, no_diff: bool) -> Result<()> {
        let (w, h) = self.size();
        if screen.dimensions() != (w, h) {
            bail!("image is {:?}, screen is {w}x{h}", screen.dimensions());
        }
        let rect = if no_diff || update == UpdateMode::Full {
            Some((0, 0, w, h))
        } else {
            render::diff_rect(&self.inner.mirror.lock().unwrap(), screen)
        };
        let Some((x, y, rw, rh)) = rect else {
            tracing::debug!("screen unchanged; nothing to send");
            return Ok(());
        };
        let region = image::imageops::crop_imm(screen, x, y, rw, rh).to_image();
        self.show_region(x, y, &region, levels, update, true).await
    }

    /// Blit a gray region (already quantized to `levels`) at `(x, y)`.
    pub async fn show_region(
        &self,
        x: u32,
        y: u32,
        region: &GrayImage,
        levels: u8,
        update: UpdateMode,
        wait: bool,
    ) -> Result<()> {
        let (sw, sh) = self.size();
        let (rw, rh) = region.dimensions();
        if rw == 0 || rh == 0 || x + rw > sw || y + rh > sh {
            bail!("region {rw}x{rh}+{x}+{y} outside screen {sw}x{sh}");
        }
        let format = if levels > 16 { PixelFormat::Gray8 } else { format_for_levels(levels) };
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = Frame {
            id,
            x: x as u16,
            y: y as u16,
            w: rw as u16,
            h: rh as u16,
            format,
            update: update.into(),
            data: pb_protocol::pack(format, rw as usize, rh as usize, region.as_raw()),
        };
        let sub = self.subscribe();
        let t0 = Instant::now();
        self.send(HostMsg::Frame(frame))?;
        image::imageops::replace(&mut *self.inner.mirror.lock().unwrap(), region, x as i64, y as i64);
        let _ = self.inner.events.send(DeviceEvent::Drawn { x, y, w: rw, h: rh });
        if wait {
            let dev_ms = self.wait_ack(sub, id).await?;
            tracing::debug!("frame {id} drawn: {dev_ms} ms on device, {:?} total", t0.elapsed());
        }
        Ok(())
    }

    pub async fn clear(&self, update: UpdateMode) -> Result<()> {
        let (w, h) = self.size();
        self.send(HostMsg::Clear { update: update.into() })?;
        *self.inner.mirror.lock().unwrap() = GrayImage::from_pixel(w, h, Luma([255]));
        let _ = self.inner.events.send(DeviceEvent::Drawn { x: 0, y: 0, w, h });
        self.ping().await.map(|_| ())
    }

    pub async fn refresh(&self, update: UpdateMode) -> Result<()> {
        self.send(HostMsg::Refresh { update: update.into() })?;
        self.ping().await.map(|_| ())
    }

    pub async fn set_orientation(&self, orientation: u8) -> Result<()> {
        let mut info = self.inner.info.clone();
        info.mark_unchanged();
        self.send(HostMsg::SetOrientation { orientation })?;
        tokio::time::timeout(Duration::from_secs(5), info.changed())
            .await
            .map_err(|_| anyhow!("device did not report new orientation"))??;
        Ok(())
    }

    /// Round-trip time to the device (also waits until queued commands are processed).
    pub async fn ping(&self) -> Result<Duration> {
        let nonce = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut sub = self.subscribe();
        let t0 = Instant::now();
        self.send(HostMsg::Ping { nonce })?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match sub.recv().await {
                    Ok(DeviceEvent::Pong { nonce: n }) if n == nonce => return Ok(()),
                    Ok(DeviceEvent::Disconnected) | Err(broadcast::error::RecvError::Closed) => {
                        bail!("device disconnected")
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| anyhow!("device did not respond"))??;
        Ok(t0.elapsed())
    }

    pub async fn quit(&self) -> Result<()> {
        self.send(HostMsg::Quit)?;
        // Give the writer task a moment to flush.
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok(())
    }
}

fn touch_name(k: TouchKind) -> &'static str {
    match k {
        TouchKind::Down => "down",
        TouchKind::Move => "move",
        TouchKind::Up => "up",
        TouchKind::Long => "long",
    }
}

fn key_name(k: KeyKind) -> &'static str {
    match k {
        KeyKind::Down => "down",
        KeyKind::Up => "up",
        KeyKind::Repeat => "repeat",
    }
}
