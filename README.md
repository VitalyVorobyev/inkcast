# inkcast

Use a PocketBook e-reader (developed on a PB970 InkPad Lite, firmware 6.8) as a
plain screen that you control from your computer. You don't need the PocketBook
apps, the cloud or the internet.

> Status: early. The host side and the protocol are tested against the built-in
> simulator. On-device testing is in progress.
>
> Not affiliated with PocketBook International.

```
Browser / CLI / your Rust code ──► pb (host) ──TCP :8970──► pbscreen.app (on the PocketBook)
                                       ◄──── touch, keys, device info ────
```

| Crate | What it is |
|---|---|
| `crates/pb-protocol` | Shared binary wire protocol (frames, refresh modes, events). |
| `crates/pb-agent` | `pbscreen.app`: the on-device agent. It uses the firmware's `libinkview` through [inkview-rs](https://github.com/simmsb/inkview-rs). |
| `crates/pb-host` | `pb` CLI, the `pb_host` library, and the web UI server (`web/` is embedded in the binary). |
| `xtask` | Build and deploy helpers: `cargo xtask agent | deploy | log | probe`. |

The host side builds on macOS, Linux (x86_64 and ARM) and Windows.

## 1. Build and install the agent

The agent is cross-compiled for ARMv7 with glibc 2.23. Zig is used only as the
cross-linker.

```sh
rustup target add armv7-unknown-linux-gnueabi
cargo install cargo-zigbuild        # plus Zig: brew install zig / apt install zig / winget install zig.zig
cargo xtask agent --sdk 6.8        # → target/pbscreen.app  (match your firmware: 6.5, 6.8, 6.10)
```

Connect the PocketBook over USB and pick **PC link** (file transfer) on its
screen. Then run:

```sh
cargo xtask deploy                  # copies to <volume>/applications/pbscreen.app
```

Eject the volume and unplug the cable, or reconnect it and pick **Charge**.
Then open **Applications → pbscreen** on the device. It shows its IP address
and waits for the host. Hold any hardware key to exit. The agent's log is
written to `applications/pbscreen.log`; read it with `cargo xtask log`.

## 2. Drive it

```sh
cargo install --path crates/pb-host   # installs `pb`

pb discover                           # finds agents via UDP broadcast
pb show photo.jpg                     # fit, auto-rotate, 16-gray Floyd–Steinberg, full refresh
pb show diagram.png --dither none --update partial --diff
pb show - < screenshot.png            # read the image from stdin
pb clear | pb refresh | pb rotate 2 | pb watch | pb ping | pb quit
pb serve                              # web UI on http://127.0.0.1:8980
```

`--device <ip>` (or `PB_DEVICE=<ip>`) skips discovery.

**No hardware?** Run `pb serve --sim`, or `pb sim` together with
`pb -d 127.0.0.1 show …`. The simulator writes what the device would show to
`sim-out/screen.png`.

### Web UI

- Pen, eraser, line, rectangle and text tools draw on a canvas the size of the
  device. While you draw, strokes stream to the device with fast A2 updates,
  then get a clean partial refresh. Only the changed rectangle is sent.
- Drop, paste or choose an image, set fit, rotation, dither, levels, contrast
  and gamma, preview it, then show it.
- *Draw with the device's touchscreen* turns the PocketBook into a sketch pad.
- The *Device* panel mirrors the screen and logs touches and keys.

### Library

```rust
let addr = pb_host::discover::resolve(None, std::time::Duration::from_secs(5)).await?;
let pb = pb_host::PocketBook::connect(addr).await?;
pb.show_image(&image::open("photo.jpg")?, &pb_host::ShowOpts::default()).await?;
let mut events = pb.subscribe();       // touch / key / ack events
```

## Refresh modes

| Mode | Use |
|---|---|
| `full` | Flashing refresh of the whole screen, with no ghosting. Best for photos. |
| `partial` | Non-flashing, high-quality refresh of the changed area. |
| `fast` | Faster grayscale refresh, with some ghosting. |
| `a2` | Fastest black/white refresh, for pen input and animation. |

## Transport: Wi-Fi now, USB networking if the device allows it

By default the agent listens on every IPv4 interface and broadcasts discovery
beacons. It can use Wi-Fi on a LAN or the computer's hotspot (no internet
needed), or USB networking.

For an i.MX 95 deployment, put the board and reader on a private network. On
the reader's USB volume, create `applications/pbscreen-host.txt` containing only
the i.MX 95's reader-facing IPv4 address, then restart `pbscreen`. Use a static
address or DHCP reservation for the board. With the file in place, the reader
accepts commands from that address and sends discovery beacons directly to it.
An unreadable or invalid file disables the listener and logs the error in
`pbscreen.log`. With no file, ordinary LAN discovery and first connections
remain available. This is IP filtering on a trusted network.

Run `pb --device <reader-ip> serve` on the i.MX 95 and use its default loopback
address for the generic display API. The deployment's target-selection service
can call that API locally and expose its own address to external services.
During a dropped connection, `pb serve` keeps the last confirmed e-ink image
in memory. It sends a full refresh before reporting connected again when the
reader's address, model, screen size, and orientation match. A frame
acknowledgment confirms agent processing. Measure panel settling on the actual
reader if a camera trigger depends on the displayed image.

Stock PB970 firmware only offers USB mass storage. To check whether a USB
Ethernet (CDC-ECM) gadget can be enabled, for example after rooting:

```sh
cargo xtask probe     # installs usbnet-probe.app (read-only diagnostics)
# run it on the device, reconnect as PC link, then:
cargo xtask log
```

## License

MIT. See [LICENSE](LICENSE).

## Protocol

Each message has a 12-byte header (`"PBSC"`, version, type, length) followed by
a little-endian payload. Frame data is Gray8, Gray4 or Mono1 and is
deflate-compressed. See `crates/pb-protocol/src/lib.rs`.
