//! HTTP + WebSocket server for the web UI.

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use image::{DynamicImage, GrayImage, ImageFormat};
use rust_embed::Embed;
use serde::Deserialize;
use serde_json::json;

use crate::device::{PocketBook, ShowOpts, UpdateMode};
use crate::manager::Manager;
use crate::render::{self, Dither};

#[derive(Embed)]
#[folder = "../../web"]
struct Assets;

type AppState = Arc<Manager>;

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "ok": false, "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}"))
    }
}

type ApiResult<T> = Result<T, ApiError>;

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn device(m: &Manager) -> ApiResult<PocketBook> {
    m.device().ok_or_else(|| ApiError(StatusCode::SERVICE_UNAVAILABLE, "no device connected".into()))
}

pub fn router(mgr: Arc<Manager>) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/image", post(post_image))
        .route("/api/preview", post(post_preview))
        .route("/api/clear", post(post_clear))
        .route("/api/refresh", post(post_refresh))
        .route("/api/orientation", post(post_orientation))
        .route("/api/screen.png", get(screen_png))
        .route("/api/ws", get(ws))
        .fallback(static_file)
        .layer(DefaultBodyLimit::max(64 << 20))
        .with_state(mgr)
}

pub async fn serve(mgr: Arc<Manager>, addr: SocketAddr) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("web UI on http://{}", listener.local_addr()?);
    axum::serve(listener, router(mgr)).await?;
    Ok(())
}

async fn static_file(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    match Assets::get(path) {
        Some(f) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            ([(header::CONTENT_TYPE, mime.as_ref()), (header::CACHE_CONTROL, "no-cache")], f.data).into_response()
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn status(State(m): State<AppState>) -> impl IntoResponse {
    Json(m.status())
}

/// Parse a multipart body with a `file` part and an optional JSON `opts` part.
async fn read_upload(mut mp: Multipart) -> ApiResult<(DynamicImage, ShowOpts)> {
    let mut img = None;
    let mut opts = ShowOpts::default();
    while let Some(field) = mp.next_field().await.map_err(|e| bad(e.to_string()))? {
        match field.name() {
            Some("file") => {
                let bytes = field.bytes().await.map_err(|e| bad(e.to_string()))?;
                let decoded = tokio::task::spawn_blocking(move || image::load_from_memory(&bytes))
                    .await
                    .map_err(|e| bad(e.to_string()))?
                    .map_err(|e| bad(format!("cannot decode image: {e}")))?;
                img = Some(decoded);
            }
            Some("opts") => {
                let text = field.text().await.map_err(|e| bad(e.to_string()))?;
                opts = serde_json::from_str(&text).map_err(|e| bad(format!("bad opts: {e}")))?;
            }
            _ => {}
        }
    }
    Ok((img.ok_or_else(|| bad("missing 'file' part"))?, opts))
}

async fn render_blocking(img: DynamicImage, w: u32, h: u32, opts: &ShowOpts) -> ApiResult<GrayImage> {
    let ro = opts.render.clone();
    tokio::task::spawn_blocking(move || render::render(&img, w, h, &ro))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn post_image(State(m): State<AppState>, mp: Multipart) -> ApiResult<impl IntoResponse> {
    let pb = device(&m)?;
    let (img, opts) = read_upload(mp).await?;
    let t0 = Instant::now();
    let (w, h) = pb.size();
    let rendered = render_blocking(img, w, h, &opts).await?;
    pb.show_screen(&rendered, opts.render.levels(), opts.update, opts.no_diff).await?;
    Ok(Json(json!({ "ok": true, "ms": t0.elapsed().as_millis() as u64 })))
}

async fn post_preview(State(m): State<AppState>, mp: Multipart) -> ApiResult<impl IntoResponse> {
    let (w, h) = m.device().map(|d| d.size()).unwrap_or((825, 1200));
    let (img, opts) = read_upload(mp).await?;
    let rendered = render_blocking(img, w, h, &opts).await?;
    Ok(png(&rendered))
}

fn png(img: &GrayImage) -> Response {
    let mut buf = Cursor::new(Vec::new());
    if let Err(e) = img.write_to(&mut buf, ImageFormat::Png) {
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-store")], buf.into_inner()).into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UpdateBody {
    update: Option<UpdateMode>,
}

async fn post_clear(State(m): State<AppState>, body: Option<Json<UpdateBody>>) -> ApiResult<impl IntoResponse> {
    let update = body.and_then(|b| b.0.update).unwrap_or(UpdateMode::Full);
    device(&m)?.clear(update).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn post_refresh(State(m): State<AppState>, body: Option<Json<UpdateBody>>) -> ApiResult<impl IntoResponse> {
    let update = body.and_then(|b| b.0.update).unwrap_or(UpdateMode::Full);
    device(&m)?.refresh(update).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct OrientationBody {
    orientation: u8,
}

async fn post_orientation(State(m): State<AppState>, Json(b): Json<OrientationBody>) -> ApiResult<impl IntoResponse> {
    if b.orientation > 3 {
        return Err(bad("orientation must be 0..=3"));
    }
    device(&m)?.set_orientation(b.orientation).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn screen_png(State(m): State<AppState>) -> ApiResult<Response> {
    Ok(png(&device(&m)?.mirror()))
}

async fn ws(State(m): State<AppState>, up: WebSocketUpgrade) -> Response {
    up.max_message_size(32 << 20).on_upgrade(move |sock| ws_session(sock, m))
}

async fn ws_session(sock: WebSocket, m: AppState) {
    let (mut tx, mut rx) = sock.split();
    let mut events = m.subscribe();

    let mut first = serde_json::to_value(m.status()).unwrap_or_default();
    first["type"] = "status".into();
    if tx.send(Message::Text(first.to_string().into())).await.is_err() {
        return;
    }

    let send_task = tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(text) => {
                    if tx.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });

    while let Some(Ok(msg)) = rx.next().await {
        if let Message::Binary(data) = msg {
            if let Err(e) = live_region(&m, data).await {
                tracing::debug!("live region rejected: {}", e.1);
            }
        }
    }
    send_task.abort();
}

/// Binary live-draw message (little-endian):
/// `op=1 u8 | update u8 | levels u8 | dither u8 | x u16 | y u16 | w u16 | h u16 | gray8[w*h]`
///
/// `update`: 0 full, 1 partial, 2 fast, 3 a2, 4 none.
/// `dither`: 0 none, 1 ordered, 2 floyd, 3 atkinson.
async fn live_region(m: &Manager, data: Bytes) -> ApiResult<()> {
    if data.len() < 12 || data[0] != 1 {
        return Err(bad("bad live message"));
    }
    let update = match data[1] {
        0 => UpdateMode::Full,
        1 => UpdateMode::Partial,
        2 => UpdateMode::Fast,
        3 => UpdateMode::A2,
        _ => UpdateMode::None,
    };
    let levels = data[2].clamp(2, 16);
    let dither = match data[3] {
        1 => Dither::Ordered,
        2 => Dither::Floyd,
        3 => Dither::Atkinson,
        _ => Dither::None,
    };
    let rd = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]) as u32;
    let (x, y, w, h) = (rd(4), rd(6), rd(8), rd(10));
    let px = &data[12..];
    if px.len() != (w * h) as usize {
        return Err(bad("live message size mismatch"));
    }
    let pb = device(m)?;
    let mut region = GrayImage::from_raw(w, h, px.to_vec()).ok_or_else(|| bad("bad region"))?;
    render::quantize(&mut region, levels, dither, x, y);
    pb.show_region(x, y, &region, levels, update, false).await?;
    Ok(())
}
