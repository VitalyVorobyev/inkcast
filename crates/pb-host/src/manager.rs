//! Keeps a connection to a device alive (discover → connect → reconnect)
//! and fans out status/device events as JSON for web clients.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use image::GrayImage;
use pb_protocol::DeviceInfo;
use serde::Serialize;
use tokio::sync::{broadcast, watch};

use crate::device::{DeviceEvent, InfoJson, PocketBook, UpdateMode};
use crate::discover;

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub connected: bool,
    pub addr: Option<String>,
    pub info: Option<InfoJson>,
    /// What the manager is currently doing, for display.
    pub state: String,
}

pub struct Manager {
    target: Option<String>,
    current: watch::Sender<Option<PocketBook>>,
    status: watch::Sender<Status>,
    events: broadcast::Sender<String>,
}

struct SavedScreen {
    addr: SocketAddr,
    info: DeviceInfo,
    image: GrayImage,
}

impl SavedScreen {
    fn matches(&self, pb: &PocketBook) -> bool {
        let info = pb.info();
        self.addr == pb.addr()
            && self.info.model == info.model
            && self.info.orientation == info.orientation
            && self.image.dimensions() == (info.width as u32, info.height as u32)
    }
}

impl Manager {
    pub fn new(target: Option<String>) -> Arc<Self> {
        let (current, _) = watch::channel(None);
        let (status, _) = watch::channel(Status {
            connected: false,
            addr: None,
            info: None,
            state: "starting".into(),
        });
        let (events, _) = broadcast::channel(1024);
        Arc::new(Self { target, current, status, events })
    }

    pub fn device(&self) -> Option<PocketBook> {
        self.current.borrow().clone().filter(|d| d.is_alive())
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// JSON event stream: `{"type":"status",…}` plus every [`DeviceEvent`].
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.events.subscribe()
    }

    fn set_status(&self, s: Status) {
        let mut v = serde_json::to_value(&s).unwrap_or_default();
        v["type"] = "status".into();
        let _ = self.events.send(v.to_string());
        self.status.send_replace(s);
    }

    fn set_state(&self, state: &str) {
        let mut s = self.status();
        s.connected = false;
        s.state = state.into();
        self.set_status(s);
    }

    /// Run forever, maintaining the connection.
    pub async fn run(self: Arc<Self>) {
        let mut saved: Option<SavedScreen> = None;
        loop {
            self.set_state("searching");
            let addr = match discover::resolve(self.target.as_deref(), Duration::from_secs(3)).await {
                Ok(a) => a,
                Err(e) => {
                    tracing::debug!("{e:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            self.set_state(&format!("connecting to {addr}"));
            let pb = match PocketBook::connect(addr).await {
                Ok(pb) => pb,
                Err(e) => {
                    tracing::warn!("{e:#}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            let mut sub = pb.subscribe();
            if let Some(screen) = saved.as_ref().filter(|screen| screen.matches(&pb)) {
                self.set_state("restoring screen");
                // The saved framebuffer already contains the displayed grayscale values.
                if let Err(e) = pb.show_screen(&screen.image, 255, UpdateMode::Full, true).await {
                    tracing::warn!("could not restore the screen at {addr}: {e:#}");
                    pb.disconnect();
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            }
            tracing::info!("connected to {} at {addr}", pb.info().model);
            self.current.send_replace(Some(pb.clone()));
            self.publish_connected(&pb);

            let heartbeat = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    if let Err(e) = pb.ping().await {
                        tracing::warn!("device heartbeat failed: {e:#}");
                        break;
                    }
                }
            };
            tokio::pin!(heartbeat);
            loop {
                let event = tokio::select! {
                    _ = pb.closed() => break,
                    _ = &mut heartbeat => {
                        pb.disconnect();
                        break;
                    }
                    event = sub.recv() => event,
                };
                match event {
                    Ok(DeviceEvent::Disconnected) | Err(broadcast::error::RecvError::Closed) => break,
                    Ok(ev) => {
                        if matches!(ev, DeviceEvent::Info(_)) {
                            self.publish_connected(&pb);
                        }
                        if let Ok(s) = serde_json::to_string(&ev) {
                            let _ = self.events.send(s);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
            tracing::warn!("device disconnected");
            self.current.send_replace(None);
            self.set_state("disconnected");
            saved = pb.confirmed_screen().await.map(|image| SavedScreen { addr, info: pb.info(), image });
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    fn publish_connected(&self, pb: &PocketBook) {
        self.set_status(Status {
            connected: true,
            addr: Some(pb.addr().to_string()),
            info: Some(InfoJson::from(&pb.info())),
            state: "connected".into(),
        });
    }
}
