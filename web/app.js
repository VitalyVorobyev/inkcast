// PocketBook Screen — web UI. Plain ES module, no build step.

const $ = (id) => document.getElementById(id);
const canvas = $("canvas");
const ctx = canvas.getContext("2d", { willReadFrequently: true });
const overlay = $("overlay");
const octx = overlay.getContext("2d");
const device = $("device");
const stage = $("stage");

const UPDATE = { full: 0, partial: 1, fast: 2, a2: 3, none: 4 };
const DITHER = { none: 0, ordered: 1, floyd: 2, atkinson: 3 };

const state = {
  tool: "pen",
  color: "#000000",
  connected: false,
  width: 825,
  height: 1200,
  undo: [],
  ws: null,
  file: null,
  previewOn: false,
};

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

let toastTimer;
function toast(msg, isError = false) {
  const t = $("toast");
  t.textContent = msg;
  t.classList.toggle("error", isError);
  t.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.hidden = true), isError ? 5000 : 2200);
}

function log(text) {
  const li = document.createElement("li");
  const time = document.createElement("time");
  time.textContent = new Date().toLocaleTimeString([], { hour12: false });
  li.append(time, text);
  const ol = $("log");
  ol.prepend(li);
  while (ol.children.length > 60) ol.lastChild.remove();
}

async function api(path, init) {
  const r = await fetch(path, init);
  if (!r.ok) {
    let msg = `${r.status} ${r.statusText}`;
    try { msg = (await r.json()).error || msg; } catch {}
    throw new Error(msg);
  }
  return r;
}

const postJson = (path, body) =>
  api(path, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body ?? {}) });

function clampRect(x0, y0, x1, y1) {
  const x = Math.max(0, Math.floor(Math.min(x0, x1)));
  const y = Math.max(0, Math.floor(Math.min(y0, y1)));
  const xe = Math.min(state.width, Math.ceil(Math.max(x0, x1)));
  const ye = Math.min(state.height, Math.ceil(Math.max(y0, y1)));
  return xe > x && ye > y ? { x, y, w: xe - x, h: ye - y } : null;
}

function unionRect(a, b) {
  if (!a) return b;
  if (!b) return a;
  const x = Math.min(a.x, b.x), y = Math.min(a.y, b.y);
  return { x, y, w: Math.max(a.x + a.w, b.x + b.w) - x, h: Math.max(a.y + a.h, b.y + b.h) - y };
}

// ---------------------------------------------------------------------------
// Canvas sizing & history
// ---------------------------------------------------------------------------

function resizeCanvas(w, h) {
  if (canvas.width === w && canvas.height === h) return;
  for (const c of [canvas, overlay]) { c.width = w; c.height = h; }
  ctx.fillStyle = "#fff";
  ctx.fillRect(0, 0, w, h);
  state.undo = [];
  layout();
}

function layout() {
  const r = stage.getBoundingClientRect();
  const s = Math.min((r.width - 80) / state.width, (r.height - 110) / state.height, 1.5);
  device.style.width = `${Math.max(100, state.width * s)}px`;
  device.style.height = `${Math.max(100, state.height * s)}px`;
  $("stage-meta").textContent = `${state.width} × ${state.height} px · ${Math.round(s * 100)}%`;
}
new ResizeObserver(layout).observe(stage);

function snapshot() {
  state.undo.push(ctx.getImageData(0, 0, canvas.width, canvas.height));
  if (state.undo.length > 30) state.undo.shift();
}

function undo() {
  const img = state.undo.pop();
  if (!img) return toast("Nothing to undo");
  ctx.putImageData(img, 0, 0);
  sync();
}

// ---------------------------------------------------------------------------
// Talking to the device
// ---------------------------------------------------------------------------

/** Send the canvas; the server transmits only the changed rectangle. */
let syncChain = Promise.resolve();
function sync(update = "partial") {
  if (!state.connected) return syncChain;
  syncChain = syncChain.then(async () => {
    const blob = await new Promise((res) => canvas.toBlob(res, "image/png"));
    const fd = new FormData();
    fd.append("file", blob, "canvas.png");
    fd.append("opts", JSON.stringify({
      fit: "stretch", rotate: "0", dither: "none", levels: 16, update, background: 255,
    }));
    try { await api("/api/image", { method: "POST", body: fd }); }
    catch (e) { toast(`Push failed: ${e.message}`, true); }
  });
  return syncChain;
}

/** Stream a rectangle of the canvas over the WebSocket (no waiting). */
function sendRegion(rect, update = "a2", levels = 2, dither = "none") {
  const ws = state.ws;
  if (!rect || !ws || ws.readyState !== WebSocket.OPEN || !state.connected) return;
  if (ws.bufferedAmount > 4 << 20) return; // don't pile up behind a slow link
  const { x, y, w, h } = rect;
  const px = ctx.getImageData(x, y, w, h).data;
  const buf = new Uint8Array(12 + w * h);
  const dv = new DataView(buf.buffer);
  buf[0] = 1; buf[1] = UPDATE[update]; buf[2] = levels; buf[3] = DITHER[dither];
  dv.setUint16(4, x, true); dv.setUint16(6, y, true);
  dv.setUint16(8, w, true); dv.setUint16(10, h, true);
  for (let i = 0, j = 12; i < px.length; i += 4, j++) {
    buf[j] = (px[i] * 299 + px[i + 1] * 587 + px[i + 2] * 114) / 1000;
  }
  ws.send(buf);
}

async function pull() {
  if (!state.connected) return;
  const r = await api(`/api/screen.png?t=${Date.now()}`);
  const bmp = await createImageBitmap(await r.blob());
  ctx.drawImage(bmp, 0, 0);
}

let mirrorTimer = null;
function refreshMirror() {
  if (mirrorTimer) return;
  mirrorTimer = setTimeout(() => {
    mirrorTimer = null;
    if (state.connected) $("mirror").src = `/api/screen.png?t=${Date.now()}`;
  }, 350);
}

function imageOpts(extra = {}) {
  return {
    fit: $("fit").value,
    rotate: $("rotate").value,
    dither: $("dither").value,
    levels: Number($("levels").value),
    update: $("update").value,
    background: Number($("background").value),
    contrast: Number($("contrast").value),
    brightness: Number($("brightness").value),
    gamma: Number($("gamma").value),
    invert: $("invert").checked,
    no_diff: true,
    ...extra,
  };
}

function imageForm() {
  const fd = new FormData();
  fd.append("file", state.file, state.file.name || "image");
  fd.append("opts", JSON.stringify(imageOpts()));
  return fd;
}

async function showImage() {
  if (!state.file) return;
  if (!state.connected) return toast("No device connected", true);
  const btn = $("btn-show");
  btn.disabled = true;
  btn.textContent = "Sending…";
  try {
    snapshot();
    const r = await (await api("/api/image", { method: "POST", body: imageForm() })).json();
    await pull();
    hidePreview();
    toast(`Shown in ${r.ms} ms`);
  } catch (e) {
    toast(`Show failed: ${e.message}`, true);
  } finally {
    btn.disabled = false;
    btn.textContent = "Show on device";
  }
}

async function togglePreview() {
  if (state.previewOn) return hidePreview();
  if (!state.file) return;
  try {
    const r = await api("/api/preview", { method: "POST", body: imageForm() });
    const url = URL.createObjectURL(await r.blob());
    const img = $("preview");
    if (img.src) URL.revokeObjectURL(img.src);
    img.src = url;
    img.hidden = false;
    state.previewOn = true;
    $("btn-preview").textContent = "Hide preview";
  } catch (e) {
    toast(`Preview failed: ${e.message}`, true);
  }
}

function hidePreview() {
  $("preview").hidden = true;
  state.previewOn = false;
  $("btn-preview").textContent = "Preview";
}

function setFile(file) {
  if (!file || !file.type.startsWith("image/")) return;
  state.file = file;
  $("btn-show").disabled = false;
  $("btn-preview").disabled = false;
  log(`image: ${file.name || "pasted"} (${Math.round(file.size / 1024)} KiB)`);
  if (state.previewOn) { hidePreview(); togglePreview(); }
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

const live = { rect: null, timer: null, stroke: null };

function brushColor() { return state.tool === "eraser" ? "#ffffff" : state.color; }
function brushSize() { return Number($("size").value) * (state.tool === "eraser" ? 3 : 1); }

function liveDither() {
  const c = brushColor();
  return c === "#000000" || c === "#ffffff" ? "none" : "ordered";
}

function queueLive(rect) {
  live.rect = unionRect(live.rect, rect);
  live.stroke = unionRect(live.stroke, rect);
  if (!$("live").checked || live.timer) return;
  live.timer = setTimeout(() => {
    live.timer = null;
    sendRegion(live.rect, "a2", 2, liveDither());
    live.rect = null;
  }, 40);
}

function endStroke() {
  clearTimeout(live.timer);
  live.timer = null;
  live.rect = null;
  live.stroke = null;
  sync("partial");
}

function segment(a, b) {
  const size = brushSize();
  ctx.strokeStyle = brushColor();
  ctx.lineWidth = size;
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  ctx.beginPath();
  ctx.moveTo(a.x, a.y);
  ctx.lineTo(b.x + 0.01, b.y);
  ctx.stroke();
  const p = size / 2 + 2;
  queueLive(clampRect(Math.min(a.x, b.x) - p, Math.min(a.y, b.y) - p, Math.max(a.x, b.x) + p, Math.max(a.y, b.y) + p));
}

function drawShape(c, from, to) {
  c.strokeStyle = c.fillStyle = state.color;
  c.lineWidth = Number($("size").value);
  c.lineCap = "round";
  c.beginPath();
  if (state.tool === "line") {
    c.moveTo(from.x, from.y);
    c.lineTo(to.x, to.y);
    c.stroke();
  } else if ($("fill").checked) {
    c.fillRect(from.x, from.y, to.x - from.x, to.y - from.y);
  } else {
    c.strokeRect(from.x, from.y, to.x - from.x, to.y - from.y);
  }
}

function toCanvas(e) {
  const r = canvas.getBoundingClientRect();
  return { x: ((e.clientX - r.left) * canvas.width) / r.width, y: ((e.clientY - r.top) * canvas.height) / r.height };
}

let drag = null;
canvas.addEventListener("pointerdown", (e) => {
  if (e.button !== 0) return;
  hidePreview();
  const p = toCanvas(e);
  if (state.tool === "text") {
    e.preventDefault(); // keep the default mousedown from stealing focus from the text box
    return startText(p);
  }
  canvas.setPointerCapture(e.pointerId);
  snapshot();
  drag = { start: p, last: p };
  if (state.tool === "pen" || state.tool === "eraser") segment(p, p);
});

canvas.addEventListener("pointermove", (e) => {
  if (!drag) return;
  const pts = e.getCoalescedEvents ? e.getCoalescedEvents() : [e];
  for (const ev of pts) {
    const p = toCanvas(ev);
    if (state.tool === "pen" || state.tool === "eraser") segment(drag.last, p);
    drag.last = p;
  }
  if (state.tool === "line" || state.tool === "rect") {
    octx.clearRect(0, 0, overlay.width, overlay.height);
    drawShape(octx, drag.start, drag.last);
  }
});

function finishDrag() {
  if (!drag) return;
  if (state.tool === "line" || state.tool === "rect") {
    octx.clearRect(0, 0, overlay.width, overlay.height);
    drawShape(ctx, drag.start, drag.last);
  }
  drag = null;
  endStroke();
}
canvas.addEventListener("pointerup", finishDrag);
canvas.addEventListener("pointercancel", finishDrag);

// Text tool: an in-place textarea, committed with Enter (Shift+Enter = newline).
const textInput = $("text-input");
let textAt = null;

function startText(p) {
  if (textAt) commitText();
  textAt = p;
  const scale = canvas.getBoundingClientRect().width / canvas.width;
  const fs = Number($("font").value);
  Object.assign(textInput.style, {
    left: `${p.x * scale}px`,
    top: `${p.y * scale}px`,
    fontSize: `${fs * scale}px`,
    color: state.color,
  });
  textInput.value = "";
  textInput.rows = 1;
  textInput.hidden = false;
  textInput.focus();
  requestAnimationFrame(() => textInput.focus());
}

function commitText() {
  const text = textInput.value;
  const at = textAt;
  textInput.hidden = true;
  textAt = null;
  if (!text.trim() || !at) return;
  snapshot();
  const fs = Number($("font").value);
  ctx.fillStyle = state.color;
  ctx.font = `${fs}px ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif`;
  ctx.textBaseline = "top";
  text.split("\n").forEach((line, i) => ctx.fillText(line, at.x, at.y + i * fs * 1.15));
  sync("partial");
}

textInput.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); commitText(); }
  else if (e.key === "Escape") { textInput.hidden = true; textAt = null; }
  e.stopPropagation();
});
textInput.addEventListener("input", () => { textInput.rows = textInput.value.split("\n").length; });
textInput.addEventListener("blur", () => { if (textAt) commitText(); });

// Device touchscreen → draw on canvas (if enabled).
let touchLast = null;
function onDeviceTouch(ev) {
  const dot = document.createElement("i");
  const r = canvas.getBoundingClientRect();
  dot.style.left = `${(ev.x / canvas.width) * r.width}px`;
  dot.style.top = `${(ev.y / canvas.height) * r.height}px`;
  if (ev.kind !== "move") { $("touches").append(dot); setTimeout(() => dot.remove(), 1000); }
  if (!$("touch-draw").checked) return;
  const p = { x: ev.x, y: ev.y };
  if (ev.kind === "down") { snapshot(); touchLast = p; segment(p, p); }
  else if (ev.kind === "move" && touchLast) { segment(touchLast, p); touchLast = p; }
  else if (ev.kind === "up" && touchLast) { segment(touchLast, p); touchLast = null; endStroke(); }
}

// ---------------------------------------------------------------------------
// Status & WebSocket
// ---------------------------------------------------------------------------

function setStatus(s) {
  const el = $("status");
  const wasConnected = state.connected;
  state.connected = s.connected;
  el.dataset.state = s.connected ? "online" : s.state === "searching" ? "searching" : "offline";
  if (s.connected && s.info) {
    const i = s.info;
    const parts = [i.model || "PocketBook", `${i.width}×${i.height}`];
    if (i.dpi) parts.push(`${i.dpi} dpi`);
    if (i.battery != null) parts.push(`battery ${i.battery}%`);
    parts.push(s.addr);
    $("status-text").textContent = parts.join(" · ");
    $("orientation").value = String(i.orientation);
    const dimsChanged = i.width !== state.width || i.height !== state.height;
    state.width = i.width;
    state.height = i.height;
    resizeCanvas(i.width, i.height);
    if (!wasConnected || dimsChanged) pull().catch(() => {});
    refreshMirror();
  } else {
    $("status-text").textContent =
      s.state === "searching" ? "Looking for the device on the network…" : `Not connected (${s.state})`;
  }
  layout();
}

function connectWs() {
  const ws = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/api/ws`);
  ws.binaryType = "arraybuffer";
  state.ws = ws;
  ws.onmessage = (m) => {
    let ev;
    try { ev = JSON.parse(m.data); } catch { return; }
    switch (ev.type) {
      case "status": setStatus(ev); break;
      case "drawn": refreshMirror(); break;
      case "touch": onDeviceTouch(ev); if (ev.kind !== "move") log(`touch ${ev.kind} ${ev.x},${ev.y}`); break;
      case "key": log(`key ${ev.kind} 0x${ev.code.toString(16)}`); break;
      case "log": log(`device: ${ev.text}`); break;
      case "info": break;
    }
  };
  ws.onclose = () => {
    setStatus({ connected: false, state: "server offline" });
    setTimeout(connectWs, 1500);
  };
}

// ---------------------------------------------------------------------------
// Controls
// ---------------------------------------------------------------------------

function setTool(t) {
  state.tool = t;
  document.querySelectorAll(".tool").forEach((b) => b.classList.toggle("active", b.dataset.tool === t));
  canvas.style.cursor = t === "text" ? "text" : "crosshair";
}
document.querySelectorAll(".tool").forEach((b) => b.addEventListener("click", () => setTool(b.dataset.tool)));

document.querySelectorAll(".swatch").forEach((b) =>
  b.addEventListener("click", () => {
    state.color = b.dataset.color;
    document.querySelectorAll(".swatch").forEach((s) => s.classList.toggle("active", s === b));
    if (state.tool === "eraser") setTool("pen");
  }),
);

for (const [id, digits] of [["size", 0], ["font", 0], ["contrast", 2], ["brightness", 2], ["gamma", 2]]) {
  const input = $(id), out = $(`${id}-out`);
  const upd = () => (out.textContent = Number(input.value).toFixed(digits));
  input.addEventListener("input", upd);
  upd();
}
for (const id of ["fit", "rotate", "dither", "levels", "background", "contrast", "brightness", "gamma", "invert"]) {
  $(id).addEventListener("change", () => { if (state.previewOn) { hidePreview(); togglePreview(); } });
}

$("btn-undo").addEventListener("click", undo);
$("btn-sync").addEventListener("click", () => sync("partial").then(() => toast("Pushed")));
$("btn-pull").addEventListener("click", () => { snapshot(); pull().catch((e) => toast(e.message, true)); });
$("btn-show").addEventListener("click", showImage);
$("btn-preview").addEventListener("click", togglePreview);
$("file").addEventListener("change", (e) => setFile(e.target.files[0]));

$("btn-refresh").addEventListener("click", () =>
  postJson("/api/refresh", { update: "full" }).catch((e) => toast(e.message, true)));

$("btn-clear").addEventListener("click", async () => {
  snapshot();
  ctx.fillStyle = "#fff";
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  hidePreview();
  try { await postJson("/api/clear", { update: "full" }); } catch (e) { toast(e.message, true); }
});

$("orientation").addEventListener("change", (e) =>
  postJson("/api/orientation", { orientation: Number(e.target.value) }).catch((err) => toast(err.message, true)));

// Drag & drop / paste images.
let dragDepth = 0;
stage.addEventListener("dragenter", (e) => { e.preventDefault(); dragDepth++; stage.classList.add("dragging"); });
stage.addEventListener("dragleave", () => { if (--dragDepth <= 0) { dragDepth = 0; stage.classList.remove("dragging"); } });
stage.addEventListener("dragover", (e) => e.preventDefault());
stage.addEventListener("drop", (e) => {
  e.preventDefault();
  dragDepth = 0;
  stage.classList.remove("dragging");
  const f = [...e.dataTransfer.files].find((f) => f.type.startsWith("image/"));
  if (f) { setFile(f); showImage(); }
});
window.addEventListener("paste", (e) => {
  const item = [...e.clipboardData.items].find((i) => i.type.startsWith("image/"));
  if (item) { setFile(item.getAsFile()); showImage(); }
});

window.addEventListener("keydown", (e) => {
  if (e.target.matches("input, textarea, select")) return;
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "z") { e.preventDefault(); return undo(); }
  const tools = { p: "pen", e: "eraser", l: "line", r: "rect", t: "text" };
  const t = tools[e.key.toLowerCase()];
  if (t && !e.metaKey && !e.ctrlKey) setTool(t);
});

// ---------------------------------------------------------------------------

ctx.fillStyle = "#fff";
ctx.fillRect(0, 0, canvas.width, canvas.height);
setTool("pen");
layout();
connectWs();
