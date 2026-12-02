//! `pbscreen.app` — runs on the PocketBook and turns it into a screen driven
//! over the network by `pb` on the host.
//!
//! Threads:
//! - InkView main thread: owns the screen. A 20 ms timer drains [`net::UiCmd`]s,
//!   blits pixels into the canvas and triggers e-ink refreshes.
//! - Network threads (see [`net`]): TCP server, per-connection reader, UDP beacon.

mod diag;
mod log;
mod net;

use std::ffi::{c_char, c_int, CStr, CString};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use inkview::bindings::{self, Inkview};
use inkview::event::Key;
use inkview::Event;
use net::{UiCmd, UiEvent};
use pb_protocol::{DeviceInfo, DeviceMsg, KeyKind, TouchKind, Update, TCP_PORT};

const TICK_MS: c_int = 20;
const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

static IV: OnceLock<&'static Inkview> = OnceLock::new();
static RX: Mutex<Option<Receiver<UiEvent>>> = Mutex::new(None);
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn iv() -> &'static Inkview {
    IV.get().expect("inkview not loaded")
}

/// UI-thread state.
struct State {
    /// Shadow copy of what the host drew (logical size), used to repaint.
    shadow: Vec<u8>,
    width: i32,
    height: i32,
    /// True once the host has drawn anything; until then we show the status screen.
    host_drew: bool,
    host: Option<SocketAddr>,
    addrs: Vec<Ipv4Addr>,
    ticks: u64,
    last_battery: i32,
    diag_shown: u8,
}

#[derive(Default)]
struct Dirty {
    full: bool,
    partial: Option<Rect>,
    fast: Option<Rect>,
    a2: Option<Rect>,
}

#[derive(Clone, Copy)]
struct Rect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Rect {
    fn union(a: Option<Rect>, b: Rect) -> Option<Rect> {
        Some(match a {
            None => b,
            Some(a) => Rect { x0: a.x0.min(b.x0), y0: a.y0.min(b.y0), x1: a.x1.max(b.x1), y1: a.y1.max(b.y1) },
        })
    }
}

fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

struct Canvas {
    width: i32,
    height: i32,
    stride: usize,
    bpp: usize,
    addr: *mut u8,
}

impl Canvas {
    fn write_gray_row(&mut self, x: i32, y: i32, src: &[u8]) {
        if y >= self.height || x >= self.width {
            return;
        }
        let n = src.len().min((self.width - x) as usize);
        unsafe {
            let row = self.addr.add(y as usize * self.stride + x as usize * self.bpp);
            if self.bpp == 1 {
                std::ptr::copy_nonoverlapping(src.as_ptr(), row, n);
            } else {
                for (i, &gray) in src[..n].iter().enumerate() {
                    std::ptr::write_bytes(row.add(i * self.bpp), gray, self.bpp);
                }
            }
        }
    }

    fn repaint(&mut self, shadow: &[u8], width: i32) {
        if width > 0 {
            for (y, row) in shadow.chunks_exact(width as usize).take(self.height.max(0) as usize).enumerate() {
                self.write_gray_row(0, y as i32, row);
            }
        }
    }
}

fn canvas() -> Option<Canvas> {
    let iv = iv();
    unsafe {
        let mut c = iv.GetCanvas();
        if c.is_null() && iv.GetTaskFramebuffer.is_ok() {
            c = iv.GetTaskFramebuffer(iv.GetCurrentTask());
        }
        let c = c.as_ref()?;
        if c.addr.is_null() {
            return None;
        }
        Some(Canvas {
            width: c.width,
            height: c.height,
            stride: c.scanline as usize,
            bpp: (c.depth.max(8) >> 3) as usize,
            addr: c.addr,
        })
    }
}

fn device_info(st: &State) -> DeviceInfo {
    let iv = iv();
    let c = canvas();
    unsafe {
        DeviceInfo {
            width: st.width as u16,
            height: st.height as u16,
            dpi: if iv.get_screen_dpi.is_ok() { iv.get_screen_dpi() as u16 } else { 0 },
            depth: c.map_or(8, |c| (c.bpp * 8) as u8),
            orientation: iv.GetOrientation() as u8,
            battery: match iv.GetBatteryPower() {
                b @ 0..=100 => b as u8,
                _ => 255,
            },
            model: cstr(iv.GetDeviceModel()),
            firmware: cstr(iv.GetSoftwareVersion()),
            agent_version: AGENT_VERSION.into(),
        }
    }
}

fn publish_info(st: &State, connection: Option<u64>) {
    let info = device_info(st);
    *net::INFO.lock().unwrap() = Some(info.clone());
    net::send_to(connection, &DeviceMsg::Info(info));
}

/// Re-read screen geometry (after start or orientation change) and reset the shadow.
fn reset_geometry(st: &mut State) {
    let (w, h) = match canvas() {
        Some(c) => (c.width, c.height),
        None => unsafe { (iv().ScreenWidth(), iv().ScreenHeight()) },
    };
    st.width = w;
    st.height = h;
    st.shadow = vec![255; (w.max(0) * h.max(0)) as usize];
}

/// Copy gray8 pixels into the canvas and the shadow buffer (clipped).
fn blit(st: &mut State, x: i32, y: i32, w: i32, h: i32, gray: &[u8]) -> Option<Rect> {
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(st.width);
    let y1 = (y + h).min(st.height);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let cw = (x1 - x0) as usize;
    let mut c = canvas();
    for yy in y0..y1 {
        let src_off = ((yy - y) * w + (x0 - x)) as usize;
        let src = &gray[src_off..src_off + cw];
        let sh_off = (yy * st.width + x0) as usize;
        st.shadow[sh_off..sh_off + cw].copy_from_slice(src);
        if let Some(c) = &mut c {
            c.write_gray_row(x0, yy, src);
        }
    }
    Some(Rect { x0, y0, x1, y1 })
}

fn repaint_shadow(st: &State) {
    if let Some(mut c) = canvas() {
        c.repaint(&st.shadow, st.width);
    }
}

fn draw_status(st: &State) {
    let iv = iv();
    let font_name = CString::new("LiberationSans").unwrap();
    let bold_name = CString::new("LiberationSans-Bold").unwrap();
    let (w, h) = (st.width, st.height);
    let lines: Vec<String> = {
        let mut l = vec![];
        if st.addrs.is_empty() {
            l.push("No network yet — connecting to Wi-Fi…".to_string());
        } else {
            for a in &st.addrs {
                l.push(format!("{a}:{TCP_PORT}"));
            }
        }
        l
    };
    unsafe {
        iv.ClearScreen();
        let title = iv.OpenFont(bold_name.as_ptr(), 48, 1);
        let body = iv.OpenFont(font_name.as_ptr(), 30, 1);
        let small = iv.OpenFont(font_name.as_ptr(), 24, 1);

        iv.FillArea(0, 0, w, 8, bindings::BLACK as c_int);
        iv.SetFont(title, bindings::BLACK as c_int);
        let t = CString::new("PocketBook Screen").unwrap();
        iv.DrawTextRect(0, h / 5, w, 60, t.as_ptr(), bindings::ALIGN_CENTER as c_int);

        iv.SetFont(body, bindings::BLACK as c_int);
        let mut y = h / 5 + 120;
        let state = match st.host {
            Some(h) => format!("Host connected: {}", h.ip()),
            None => "Waiting for host…".to_string(),
        };
        let s = CString::new(state).unwrap();
        iv.DrawTextRect(0, y, w, 40, s.as_ptr(), bindings::ALIGN_CENTER as c_int);
        y += 80;
        for line in &lines {
            let s = CString::new(line.as_str()).unwrap();
            iv.DrawTextRect(0, y, w, 40, s.as_ptr(), bindings::ALIGN_CENTER as c_int);
            y += 50;
        }

        let diag = match st.diag_shown {
            1 => "Diagnostics: running…",
            2 => "Diagnostics: done",
            _ => "",
        };
        if !diag.is_empty() {
            iv.SetFont(small, bindings::BLACK as c_int);
            let s = CString::new(diag).unwrap();
            iv.DrawTextRect(0, y + 30, w, 34, s.as_ptr(), bindings::ALIGN_CENTER as c_int);
        }

        iv.SetFont(small, bindings::DGRAY as c_int);
        let hints = [
            "On your Mac:  pb show picture.png",
            "or  pb serve  and open http://localhost:8980",
            "Hold any hardware key to exit",
        ];
        let mut y = h - 60 - 40 * hints.len() as i32;
        for hint in hints {
            let s = CString::new(hint).unwrap();
            iv.DrawTextRect(0, y, w, 34, s.as_ptr(), bindings::ALIGN_CENTER as c_int);
            y += 40;
        }
        let v = CString::new(format!("agent {AGENT_VERSION}")).unwrap();
        iv.DrawTextRect(0, h - 40, w - 20, 30, v.as_ptr(), bindings::ALIGN_RIGHT as c_int);

        iv.CloseFont(title);
        iv.CloseFont(body);
        iv.CloseFont(small);
        iv.FullUpdate();
    }
}

fn apply_updates(d: &Dirty) {
    let iv = iv();
    unsafe {
        if d.full {
            iv.FullUpdate();
            return;
        }
        let wh = |r: &Rect| (r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0);
        if let Some(r) = &d.partial {
            let (x, y, w, h) = wh(r);
            iv.PartialUpdate(x, y, w, h);
        }
        if let Some(r) = &d.fast {
            let (x, y, w, h) = wh(r);
            iv.DynamicUpdate(x, y, w, h);
        }
        if let Some(r) = &d.a2 {
            let (x, y, w, h) = wh(r);
            if iv.DynamicUpdateA2.is_ok() {
                iv.DynamicUpdateA2(x, y, w, h);
            } else {
                iv.DynamicUpdateBW(x, y, w, h);
            }
        }
    }
}

fn mark(d: &mut Dirty, update: Update, r: Rect) {
    match update {
        Update::None => {}
        Update::Full => d.full = true,
        Update::Partial => d.partial = Rect::union(d.partial, r),
        Update::Fast => d.fast = Rect::union(d.fast, r),
        Update::A2 => d.a2 = Rect::union(d.a2, r),
    }
}

fn whole(st: &State) -> Rect {
    Rect { x0: 0, y0: 0, x1: st.width, y1: st.height }
}

/// Timer callback on the UI thread: drain commands and draw.
extern "C" fn tick() {
    let mut quit = false;
    let mut check_network = false;
    {
        let rx_guard = RX.lock().unwrap();
        let mut st_guard = STATE.lock().unwrap();
        if let (Some(rx), Some(st)) = (rx_guard.as_ref(), st_guard.as_mut()) {
            let mut dirty = Dirty::default();
            let mut acks = Vec::new();
            let host = net::current_connection().map(|(_, peer)| peer);
            let mut status_changed = st.host != host;
            st.host = host;
            let budget = Instant::now();
            while budget.elapsed().as_millis() < 200 {
                let Ok(event) = rx.try_recv() else { break };
                let (connection, cmd) = match event {
                    UiEvent::Command { connection, cmd } => (connection, cmd),
                    UiEvent::Addresses(addrs) => {
                        st.addrs = addrs;
                        status_changed = true;
                        continue;
                    }
                };
                if !net::current_connection().is_some_and(|(active, _)| connection == active) {
                    continue;
                }
                match cmd {
                    UiCmd::Blit { id, x, y, w, h, update, gray, t0 } => {
                        st.host_drew = true;
                        if let Some(r) = blit(st, x, y, w, h, &gray) {
                            mark(&mut dirty, update, r);
                        }
                        acks.push((connection, id, t0));
                    }
                    UiCmd::Clear(update) => {
                        st.host_drew = true;
                        let (w, h) = (st.width, st.height);
                        let white = vec![255u8; (w * h) as usize];
                        blit(st, 0, 0, w, h, &white);
                        let r = whole(st);
                        mark(&mut dirty, if update == Update::None { Update::None } else { Update::Full }, r);
                    }
                    UiCmd::Refresh(update) => {
                        let r = whole(st);
                        mark(&mut dirty, update, r);
                    }
                    UiCmd::SetOrientation(o) => {
                        unsafe { iv().SetOrientation(o as c_int) };
                        reset_geometry(st);
                        st.host_drew = true;
                        unsafe { iv().ClearScreen() };
                        dirty.full = true;
                        publish_info(st, Some(connection));
                    }
                    UiCmd::Ping(nonce) => {
                        // Answer after pending draws so ping can be used as a barrier.
                        apply_updates(&dirty);
                        dirty = Dirty::default();
                        flush_acks(&mut acks);
                        net::send_to(Some(connection), &DeviceMsg::Pong { nonce });
                    }
                    UiCmd::SendInfo => publish_info(st, Some(connection)),
                    UiCmd::Quit => quit = true,
                }
            }
            apply_updates(&dirty);
            flush_acks(&mut acks);
            let diag = diag::STATE.load(std::sync::atomic::Ordering::Relaxed);
            if diag != st.diag_shown {
                st.diag_shown = diag;
                status_changed = true;
            }
            if status_changed && !st.host_drew {
                draw_status(st);
            }

            st.ticks += 1;
            // Every ~30 s: battery + keep Wi-Fi up.
            if st.ticks % (30_000 / TICK_MS as u64) == 0 {
                let b = unsafe { iv().GetBatteryPower() };
                if b != st.last_battery {
                    st.last_battery = b;
                    publish_info(st, None);
                }
                check_network = true;
            }
        }
    }
    if quit {
        exit_app();
        return;
    }
    // Outside the locks: connecting may pump InkView events (Repaint etc.).
    if check_network {
        ensure_network(false);
    }
    arm_timer();
}

fn flush_acks(acks: &mut Vec<(u64, u32, Instant)>) {
    for (connection, id, t0) in acks.drain(..) {
        net::send_to(Some(connection), &DeviceMsg::Ack { id, millis: t0.elapsed().as_millis() as u32 });
    }
}

fn arm_timer() {
    let name = c"pbscreen_tick";
    unsafe { iv().SetHardTimer(name.as_ptr(), Some(tick), TICK_MS) };
}

/// Bring Wi-Fi up if it isn't. `interactive` may show system dialogs.
fn ensure_network(interactive: bool) {
    let iv = iv();
    unsafe {
        let state = iv.QueryNetwork();
        if state & bindings::NET_CONNECTED as c_int != 0 {
            return;
        }
        // A USB network (if enabled) is enough; don't force Wi-Fi then.
        if !net::interfaces().is_empty() {
            return;
        }
        log!("network down (state 0x{state:x}); connecting");
        let rc = if !interactive && iv.NetConnectSilent.is_ok() {
            iv.NetConnectSilent(std::ptr::null())
        } else {
            iv.NetConnect(std::ptr::null())
        };
        log!("NetConnect -> {rc}");
    }
}

fn exit_app() {
    log!("exiting");
    unsafe {
        iv().SetAutoPowerOff(true);
        iv().CloseApp();
    }
}

fn key_code(k: Key) -> u16 {
    isize::try_from(k).unwrap_or(0) as u16
}

fn main() {
    log::init();
    log!("pbscreen {AGENT_VERSION} starting");
    std::thread::Builder::new().name("pb-diag".into()).spawn(diag::run).ok();
    let iv: &'static Inkview = Box::leak(Box::new(inkview::load()));
    let _ = IV.set(iv);

    let (tx, rx) = channel::<UiEvent>();
    *RX.lock().unwrap() = Some(rx);
    let mut net_tx = Some(tx);

    inkview::iv_main(iv, move |event| {
        match event {
            Event::Init => {
                unsafe {
                    iv.SetCurrentApplicationAttribute(bindings::APPLICATION_ATTRIBUTE_APPLICATION_READER, 1);
                    iv.SetAutoPowerOff(false);
                }
                let mut st = State {
                    shadow: Vec::new(),
                    width: 0,
                    height: 0,
                    host_drew: false,
                    host: None,
                    addrs: net::interfaces().into_iter().map(|(a, _)| a).collect(),
                    ticks: 0,
                    last_battery: -1,
                    diag_shown: 0,
                };
                reset_geometry(&mut st);
                let info = device_info(&st);
                log!("device: {info:?}");
                *net::INFO.lock().unwrap() = Some(info);
                draw_status(&st);
                *STATE.lock().unwrap() = Some(st);
                ensure_network(true);
                if let Some(tx) = net_tx.take() {
                    net::start(tx);
                }
                arm_timer();
            }
            Event::Show | Event::Repaint => {
                let g = STATE.lock().unwrap();
                if let Some(st) = g.as_ref() {
                    if st.host_drew {
                        repaint_shadow(st);
                        unsafe { iv.FullUpdate() };
                    } else {
                        draw_status(st);
                    }
                }
            }
            Event::PointerDown { x, y } => touch(TouchKind::Down, x, y),
            Event::PointerMove { x, y } => touch(TouchKind::Move, x, y),
            Event::PointerUp { x, y } => touch(TouchKind::Up, x, y),
            Event::KeyDown { key } => net::send(&DeviceMsg::Key { kind: KeyKind::Down, code: key_code(key) }),
            Event::KeyUp { key } => net::send(&DeviceMsg::Key { kind: KeyKind::Up, code: key_code(key) }),
            Event::KeyRepeat { key } => {
                // Long press on any key leaves the app.
                net::send(&DeviceMsg::Key { kind: KeyKind::Repeat, code: key_code(key) });
                exit_app();
            }
            Event::Exit => {
                log!("EVT_EXIT");
                unsafe { iv.SetAutoPowerOff(true) };
            }
            _ => return None,
        }
        Some(())
    });
}

fn touch(kind: TouchKind, x: i32, y: i32) {
    net::send(&DeviceMsg::Touch { kind, x: x as i16, y: y as i16 });
}

#[cfg(test)]
mod tests {
    use super::Canvas;

    #[test]
    fn repaint_preserves_shadow_and_respects_framebuffer_stride() {
        let shadow = [0, 85, 170, 255, 170, 85, 255, 0, 0];
        let mut pixels = [42; 12];
        let mut canvas = Canvas { width: 2, height: 2, stride: 6, bpp: 2, addr: pixels.as_mut_ptr() };
        canvas.repaint(&shadow, 3);
        assert_eq!(pixels, [0, 0, 85, 85, 42, 42, 255, 255, 170, 170, 42, 42]);
        assert_eq!(shadow, [0, 85, 170, 255, 170, 85, 255, 0, 0]);
    }
}
