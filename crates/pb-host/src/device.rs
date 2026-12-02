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
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex as AsyncMutex};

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
    tx: mpsc::Sender<Vec<u8>>,
    info: watch::Receiver<Option<DeviceInfo>>,
    events: broadcast::Sender<DeviceEvent>,
    screen: Mutex<Screen>,
    screen_ops: AsyncMutex<()>,
    pending_ack: Mutex<Option<(u32, oneshot::Sender<u32>)>>,
    next_id: AtomicU32,
    alive: watch::Sender<bool>,
}

struct Screen {
    mirror: GrayImage,
    orientation: u8,
    // Whether the mirror covers the whole framebuffer on this connection.
    complete: bool,
    refresh_pending: bool,
    // Last complete image submitted with a refresh and acknowledged by this agent.
    confirmed: Option<GrayImage>,
}

impl Screen {
    fn new(w: u32, h: u32, orientation: u8) -> Self {
        Self {
            mirror: GrayImage::from_pixel(w, h, Luma([255])),
            orientation,
            complete: false,
            refresh_pending: false,
            confirmed: None,
        }
    }

    fn confirm(&mut self, update: UpdateMode) {
        if self.complete && !self.refresh_pending && update != UpdateMode::None {
            self.confirmed = Some(self.mirror.clone());
        }
    }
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

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
        let (info_tx, info_rx) = watch::channel(None);
        let (alive, mut writer_open) = watch::channel(true);
        let (events, _) = broadcast::channel(1024);

        let alive_w = alive.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = writer_open.wait_for(|open| !open) => {}
                _ = async {
                    while let Some(bytes) = rx.recv().await {
                        match tokio::time::timeout(Duration::from_secs(10), wr.write_all(&bytes)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                tracing::warn!("write to device failed: {e}");
                                break;
                            }
                            Err(_) => {
                                tracing::warn!("write to device timed out");
                                break;
                            }
                        }
                    }
                }
                => {}
            }
            alive_w.send_replace(false);
        });

        let inner = Arc::new(Inner {
            addr,
            tx,
            info: info_rx,
            events: events.clone(),
            screen: Mutex::new(Screen::new(1, 1, 0)),
            screen_ops: AsyncMutex::new(()),
            pending_ack: Mutex::new(None),
            next_id: AtomicU32::new(1),
            alive: alive.clone(),
        });

        let weak = Arc::downgrade(&inner);
        let mut reader_open = alive.subscribe();
        tokio::spawn(async move {
            let read = async {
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
                                let mut screen = inner.screen.lock().unwrap();
                                let (w, h) = (i.width as u32, i.height as u32);
                                if screen.mirror.dimensions() != (w, h) || screen.orientation != i.orientation {
                                    *screen = Screen::new(w, h, i.orientation);
                                }
                            }
                            let ev = DeviceEvent::Info(InfoJson::from(&i));
                            let _ = info_tx.send(Some(i));
                            ev
                        }
                        DeviceMsg::Touch { kind, x, y } => DeviceEvent::Touch { kind: touch_name(kind), x, y },
                        DeviceMsg::Key { kind, code } => DeviceEvent::Key { kind: key_name(kind), code },
                        DeviceMsg::Ack { id, millis } => {
                            if let Some(inner) = weak.upgrade() {
                                let mut pending = inner.pending_ack.lock().unwrap();
                                if pending.as_ref().is_some_and(|(expected, _)| *expected == id) {
                                    if let Some((_, reply)) = pending.take() {
                                        let _ = reply.send(millis);
                                    }
                                }
                            }
                            DeviceEvent::Ack { id, millis }
                        }
                        DeviceMsg::Pong { nonce } => DeviceEvent::Pong { nonce },
                        DeviceMsg::Log { text } => {
                            tracing::info!("device: {text}");
                            DeviceEvent::Log { text }
                        }
                    };
                    let _ = events.send(ev);
                }
            };
            let res: Result<()> = tokio::select! {
                _ = reader_open.wait_for(|open| !open) => Ok(()),
                res = read => res,
            };
            if let Err(e) = res {
                tracing::info!("device connection closed: {e}");
            }
            alive.send_replace(false);
            let _ = events.send(DeviceEvent::Disconnected);
        });

        let pb = PocketBook { inner };
        pb.send(HostMsg::GetInfo).await?;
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
        let mut a = self.inner.alive.subscribe();
        let _ = a.wait_for(|alive| !alive).await;
    }

    pub(crate) fn disconnect(&self) {
        self.inner.alive.send_replace(false);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DeviceEvent> {
        self.inner.events.subscribe()
    }

    /// Copy of what the host believes is on the screen.
    pub fn mirror(&self) -> GrayImage {
        self.inner.screen.lock().unwrap().mirror.clone()
    }

    pub(crate) async fn confirmed_screen(&self) -> Option<GrayImage> {
        let _op = self.inner.screen_ops.lock().await;
        self.inner.screen.lock().unwrap().confirmed.clone()
    }

    async fn send(&self, msg: HostMsg) -> Result<()> {
        if !self.is_alive() {
            bail!("device disconnected");
        }
        self.inner.tx.send(msg.encode()).await.map_err(|_| anyhow!("device disconnected"))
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
        let _op = self.inner.screen_ops.lock().await;
        let (w, h) = self.size();
        if screen.dimensions() != (w, h) {
            bail!("image is {:?}, screen is {w}x{h}", screen.dimensions());
        }
        let (rect, needs_refresh) = {
            let state = self.inner.screen.lock().unwrap();
            let rect = if no_diff || update == UpdateMode::Full || !state.complete
                || (state.refresh_pending && update != UpdateMode::None)
            {
                Some((0, 0, w, h))
            } else {
                render::diff_rect(&state.mirror, screen)
            };
            let needs_refresh = rect.is_none() && update != UpdateMode::None
                && state.confirmed.as_ref() != Some(&state.mirror);
            (rect, needs_refresh)
        };
        if let Some((x, y, rw, rh)) = rect {
            let region = image::imageops::crop_imm(screen, x, y, rw, rh).to_image();
            self.send_region(x, y, &region, levels, update, true).await?;
        } else if needs_refresh {
            // An unchanged upload can still be the final refresh after live drawing.
            self.refresh_screen(update).await?;
            self.inner.screen.lock().unwrap().confirm(update);
        } else if !self.is_alive() {
            bail!("device disconnected");
        } else {
            tracing::debug!("screen unchanged; nothing to send");
        }
        Ok(())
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
        let _op = self.inner.screen_ops.lock().await;
        self.send_region(x, y, region, levels, update, wait).await
    }

    // Called with screen_ops held so diffs, wire order and mirror updates agree.
    async fn send_region(
        &self,
        x: u32,
        y: u32,
        region: &GrayImage,
        levels: u8,
        update: UpdateMode,
        wait: bool,
    ) -> Result<()> {
        let info = self.info();
        let (sw, sh) = (info.width as u32, info.height as u32);
        let (rw, rh) = region.dimensions();
        if rw == 0 || rh == 0 || x > sw || y > sh || rw > sw - x || rh > sh - y {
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
        let complete = {
            let mut state = self.inner.screen.lock().unwrap();
            // A cancelled or failed write can leave the agent's pixels ahead of ours.
            std::mem::replace(&mut state.complete, false)
        };
        if wait {
            let (reply, ack) = oneshot::channel();
            *self.inner.pending_ack.lock().unwrap() = Some((id, reply));
            let t0 = Instant::now();
            self.send(HostMsg::Frame(frame)).await?;
            let dev_ms = tokio::select! {
                biased;
                reply = tokio::time::timeout(ACK_TIMEOUT, ack) => match reply {
                    Ok(Ok(ms)) => ms,
                    Ok(Err(_)) => bail!("device disconnected"),
                    Err(_) => {
                        self.disconnect();
                        bail!("device did not acknowledge frame {id}");
                    }
                },
                _ = self.closed() => bail!("device disconnected"),
            };
            tracing::debug!("frame {id} drawn: {dev_ms} ms on device, {:?} total", t0.elapsed());
        } else {
            self.send(HostMsg::Frame(frame)).await?;
        }
        {
            let mut state = self.inner.screen.lock().unwrap();
            if state.mirror.dimensions() != (sw, sh) || state.orientation != info.orientation {
                bail!("device geometry changed during frame");
            }
            image::imageops::replace(&mut state.mirror, region, x as i64, y as i64);
            let full_frame = rw == sw && rh == sh;
            state.complete = complete || full_frame;
            if update == UpdateMode::None {
                state.refresh_pending = true;
            } else if full_frame || update == UpdateMode::Full {
                state.refresh_pending = false;
            }
            if wait {
                state.confirm(update);
            }
        }
        let _ = self.inner.events.send(DeviceEvent::Drawn { x, y, w: rw, h: rh });
        Ok(())
    }

    pub async fn clear(&self, update: UpdateMode) -> Result<()> {
        let _op = self.inner.screen_ops.lock().await;
        self.inner.screen.lock().unwrap().complete = false;
        self.send(HostMsg::Clear { update: update.into() }).await?;
        self.ping().await?;
        self.mark_cleared(update);
        Ok(())
    }

    fn mark_cleared(&self, update: UpdateMode) {
        let mut screen = self.inner.screen.lock().unwrap();
        let (w, h) = screen.mirror.dimensions();
        screen.mirror = GrayImage::from_pixel(w, h, Luma([255]));
        screen.complete = true;
        screen.refresh_pending = update == UpdateMode::None;
        screen.confirm(update);
        let _ = self.inner.events.send(DeviceEvent::Drawn { x: 0, y: 0, w, h });
    }

    pub async fn refresh(&self, update: UpdateMode) -> Result<()> {
        let _op = self.inner.screen_ops.lock().await;
        self.refresh_screen(update).await?;
        let mut screen = self.inner.screen.lock().unwrap();
        if update != UpdateMode::None {
            screen.refresh_pending = false;
            screen.confirm(update);
        }
        Ok(())
    }

    async fn refresh_screen(&self, update: UpdateMode) -> Result<()> {
        self.send(HostMsg::Refresh { update: update.into() }).await?;
        self.ping().await.map(|_| ())
    }

    pub async fn set_orientation(&self, orientation: u8) -> Result<()> {
        let _op = self.inner.screen_ops.lock().await;
        self.inner.screen.lock().unwrap().complete = false;
        self.send(HostMsg::SetOrientation { orientation }).await?;
        self.ping().await?;
        if self.info().orientation != orientation {
            bail!("device did not confirm orientation {orientation}");
        }
        self.mark_cleared(UpdateMode::Full);
        Ok(())
    }

    /// Round-trip time to the device (also waits until queued commands are processed).
    pub async fn ping(&self) -> Result<Duration> {
        let nonce = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut sub = self.subscribe();
        let t0 = Instant::now();
        self.send(HostMsg::Ping { nonce }).await?;
        let pong = async {
            loop {
                match sub.recv().await {
                    Ok(DeviceEvent::Pong { nonce: n }) if n == nonce => return Ok(()),
                    Ok(DeviceEvent::Disconnected) | Err(broadcast::error::RecvError::Closed) => {
                        bail!("device disconnected")
                    }
                    _ => {}
                }
            }
        };
        tokio::select! {
            reply = tokio::time::timeout(Duration::from_secs(10), pong) => {
                reply.map_err(|_| anyhow!("device did not respond"))??;
            }
            _ = self.closed() => bail!("device disconnected"),
        }
        Ok(t0.elapsed())
    }

    pub async fn quit(&self) -> Result<()> {
        self.send(HostMsg::Quit).await?;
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
