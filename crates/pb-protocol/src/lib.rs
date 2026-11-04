//! Binary wire protocol between the host (Mac) and the on-device agent.
//!
//! Every message is a 12-byte header followed by a payload:
//!
//! ```text
//! magic "PBSC" | version u8 | type u8 | reserved u16 | payload_len u32 (LE)
//! ```
//!
//! Host → device types are `0x01..=0x7f`, device → host types are `0x81..=0xff`.
//! All integers are little-endian. Strings are `u16 len + UTF-8 bytes`.

pub mod pixels;

use std::fmt;
use std::io::{self, Read};

pub use pixels::{pack, row_bytes, unpack};

pub const MAGIC: [u8; 4] = *b"PBSC";
pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 12;
pub const MAX_PAYLOAD: usize = 32 << 20;
/// TCP port the agent listens on.
pub const TCP_PORT: u16 = 8970;
/// UDP port the agent broadcasts discovery beacons to.
pub const DISCOVERY_PORT: u16 = 8971;
/// Beacon payload prefix: `PBSC1 <tcp_port> <model>`.
pub const BEACON_PREFIX: &str = "PBSC1";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    BadMagic,
    UnsupportedVersion(u8),
    UnknownType(u8),
    PayloadTooLarge(usize),
    Truncated,
    BadValue(&'static str),
    Inflate,
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::BadMagic => write!(f, "bad magic"),
            ProtoError::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            ProtoError::UnknownType(t) => write!(f, "unknown message type 0x{t:02x}"),
            ProtoError::PayloadTooLarge(n) => write!(f, "payload too large ({n} bytes)"),
            ProtoError::Truncated => write!(f, "truncated message"),
            ProtoError::BadValue(what) => write!(f, "invalid value for {what}"),
            ProtoError::Inflate => write!(f, "failed to decompress frame data"),
        }
    }
}

impl std::error::Error for ProtoError {}

impl From<ProtoError> for io::Error {
    fn from(e: ProtoError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, e)
    }
}

pub type Result<T> = std::result::Result<T, ProtoError>;

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

macro_rules! u8_enum {
    ($(#[$m:meta])* $name:ident { $($(#[$vm:meta])* $variant:ident = $val:expr),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum $name { $($(#[$vm])* $variant = $val),+ }

        impl $name {
            pub fn from_u8(v: u8) -> Result<Self> {
                match v {
                    $($val => Ok($name::$variant),)+
                    _ => Err(ProtoError::BadValue(stringify!($name))),
                }
            }
        }
    };
}

u8_enum!(
    /// Pixel layout of frame data. Rows are packed and padded to whole bytes.
    PixelFormat {
        /// 1 byte per pixel, 0 = black, 255 = white.
        Gray8 = 0,
        /// 2 pixels per byte, high nibble first, 0 = black, 15 = white.
        Gray4 = 1,
        /// 8 pixels per byte, MSB first, bit set = white.
        Mono1 = 2,
    }
);

u8_enum!(
    /// E-ink waveform / refresh strategy used after blitting.
    Update {
        /// Only write to the framebuffer, don't refresh the panel.
        None = 0,
        /// Full flashing refresh of the whole screen (removes ghosting).
        Full = 1,
        /// High-quality non-flashing refresh of the rectangle.
        Partial = 2,
        /// Fast grayscale refresh of the rectangle (some ghosting).
        Fast = 3,
        /// Fastest black/white refresh (A2), good for pen input / animation.
        A2 = 4,
    }
);

u8_enum!(
    TouchKind { Down = 0, Move = 1, Up = 2, Long = 3 }
);

u8_enum!(
    KeyKind { Down = 0, Up = 1, Repeat = 2 }
);

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// A rectangle of pixels to blit onto the device screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub format: PixelFormat,
    pub update: Update,
    /// Packed (uncompressed) pixel data, `row_bytes(format, w) * h` bytes.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceInfo {
    /// Logical screen width in the current orientation.
    pub width: u16,
    pub height: u16,
    pub dpi: u16,
    /// Framebuffer bits per pixel.
    pub depth: u8,
    /// InkView orientation (0 = portrait).
    pub orientation: u8,
    /// Battery percent, 255 = unknown.
    pub battery: u8,
    pub model: String,
    pub firmware: String,
    pub agent_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostMsg {
    Frame(Frame),
    /// Fill the whole screen with white and refresh.
    Clear { update: Update },
    /// Re-refresh what is already in the framebuffer.
    Refresh { update: Update },
    Ping { nonce: u32 },
    SetOrientation { orientation: u8 },
    /// Ask the device to re-send its [`DeviceInfo`].
    GetInfo,
    /// Close the agent on the device.
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceMsg {
    Info(DeviceInfo),
    Touch { kind: TouchKind, x: i16, y: i16 },
    Key { kind: KeyKind, code: u16 },
    /// Frame `id` has been drawn; `millis` is the time spent on the device.
    Ack { id: u32, millis: u32 },
    Pong { nonce: u32 },
    Log { text: String },
}

mod ty {
    pub const FRAME: u8 = 0x01;
    pub const CLEAR: u8 = 0x02;
    pub const REFRESH: u8 = 0x03;
    pub const PING: u8 = 0x04;
    pub const SET_ORIENTATION: u8 = 0x05;
    pub const GET_INFO: u8 = 0x06;
    pub const QUIT: u8 = 0x07;

    pub const INFO: u8 = 0x81;
    pub const TOUCH: u8 = 0x82;
    pub const KEY: u8 = 0x83;
    pub const ACK: u8 = 0x84;
    pub const PONG: u8 = 0x85;
    pub const LOG: u8 = 0x86;
}

const FLAG_DEFLATE: u8 = 0x01;

// ---------------------------------------------------------------------------
// Encoding helpers
// ---------------------------------------------------------------------------

struct W(Vec<u8>);

impl W {
    fn new(ty: u8) -> Self {
        let mut v = Vec::with_capacity(64);
        v.extend_from_slice(&MAGIC);
        v.push(VERSION);
        v.push(ty);
        v.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        W(v)
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn i16(&mut self, v: i16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        let b = s.as_bytes();
        let n = b.len().min(u16::MAX as usize);
        self.u16(n as u16);
        self.0.extend_from_slice(&b[..n]);
        self
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }
    fn finish(mut self) -> Vec<u8> {
        let len = (self.0.len() - HEADER_LEN) as u32;
        self.0[8..12].copy_from_slice(&len.to_le_bytes());
        self.0
    }
}

struct R<'a>(&'a [u8]);

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(ProtoError::Truncated);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn str(&mut self) -> Result<String> {
        let n = self.u16()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }
}

/// Parse a message header, returning `(type, payload_len)`.
pub fn parse_header(h: &[u8; HEADER_LEN]) -> Result<(u8, usize)> {
    if h[0..4] != MAGIC {
        return Err(ProtoError::BadMagic);
    }
    if h[4] != VERSION {
        return Err(ProtoError::UnsupportedVersion(h[4]));
    }
    let len = u32::from_le_bytes(h[8..12].try_into().unwrap()) as usize;
    if len > MAX_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(len));
    }
    Ok((h[5], len))
}

/// Blocking read of one raw message `(type, payload)`.
pub fn read_raw<Rd: Read>(r: &mut Rd) -> io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; HEADER_LEN];
    r.read_exact(&mut h)?;
    let (ty, len) = parse_header(&h)?;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((ty, payload))
}

impl HostMsg {
    /// Encode to wire bytes. Frame data is deflate-compressed.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            HostMsg::Frame(f) => {
                let compressed = miniz_oxide::deflate::compress_to_vec(&f.data, 1);
                let (flags, data) = if compressed.len() < f.data.len() {
                    (FLAG_DEFLATE, compressed.as_slice())
                } else {
                    (0, f.data.as_slice())
                };
                let mut w = W::new(ty::FRAME);
                w.u32(f.id)
                    .u16(f.x)
                    .u16(f.y)
                    .u16(f.w)
                    .u16(f.h)
                    .u8(f.format as u8)
                    .u8(f.update as u8)
                    .u8(flags)
                    .u8(0)
                    .u32(f.data.len() as u32)
                    .bytes(data);
                w.finish()
            }
            HostMsg::Clear { update } => {
                let mut w = W::new(ty::CLEAR);
                w.u8(*update as u8);
                w.finish()
            }
            HostMsg::Refresh { update } => {
                let mut w = W::new(ty::REFRESH);
                w.u8(*update as u8);
                w.finish()
            }
            HostMsg::Ping { nonce } => {
                let mut w = W::new(ty::PING);
                w.u32(*nonce);
                w.finish()
            }
            HostMsg::SetOrientation { orientation } => {
                let mut w = W::new(ty::SET_ORIENTATION);
                w.u8(*orientation);
                w.finish()
            }
            HostMsg::GetInfo => W::new(ty::GET_INFO).finish(),
            HostMsg::Quit => W::new(ty::QUIT).finish(),
        }
    }

    pub fn decode(ty: u8, payload: &[u8]) -> Result<Self> {
        let mut r = R(payload);
        Ok(match ty {
            ty::FRAME => {
                let id = r.u32()?;
                let x = r.u16()?;
                let y = r.u16()?;
                let w = r.u16()?;
                let h = r.u16()?;
                let format = PixelFormat::from_u8(r.u8()?)?;
                let update = Update::from_u8(r.u8()?)?;
                let flags = r.u8()?;
                let _reserved = r.u8()?;
                let raw_len = r.u32()? as usize;
                let expected = row_bytes(format, w as usize) * h as usize;
                if raw_len != expected || raw_len > MAX_PAYLOAD {
                    return Err(ProtoError::BadValue("frame length"));
                }
                let rest = r.rest();
                let data = if flags & FLAG_DEFLATE != 0 {
                    miniz_oxide::inflate::decompress_to_vec_with_limit(rest, raw_len)
                        .map_err(|_| ProtoError::Inflate)?
                } else {
                    rest.to_vec()
                };
                if data.len() != expected {
                    return Err(ProtoError::Truncated);
                }
                HostMsg::Frame(Frame { id, x, y, w, h, format, update, data })
            }
            ty::CLEAR => HostMsg::Clear { update: Update::from_u8(r.u8()?)? },
            ty::REFRESH => HostMsg::Refresh { update: Update::from_u8(r.u8()?)? },
            ty::PING => HostMsg::Ping { nonce: r.u32()? },
            ty::SET_ORIENTATION => HostMsg::SetOrientation { orientation: r.u8()? },
            ty::GET_INFO => HostMsg::GetInfo,
            ty::QUIT => HostMsg::Quit,
            other => return Err(ProtoError::UnknownType(other)),
        })
    }

    pub fn read_from<Rd: Read>(r: &mut Rd) -> io::Result<Self> {
        let (ty, payload) = read_raw(r)?;
        Ok(Self::decode(ty, &payload)?)
    }
}

impl DeviceMsg {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            DeviceMsg::Info(i) => {
                let mut w = W::new(ty::INFO);
                w.u16(i.width)
                    .u16(i.height)
                    .u16(i.dpi)
                    .u8(i.depth)
                    .u8(i.orientation)
                    .u8(i.battery)
                    .str(&i.model)
                    .str(&i.firmware)
                    .str(&i.agent_version);
                w.finish()
            }
            DeviceMsg::Touch { kind, x, y } => {
                let mut w = W::new(ty::TOUCH);
                w.u8(*kind as u8).i16(*x).i16(*y);
                w.finish()
            }
            DeviceMsg::Key { kind, code } => {
                let mut w = W::new(ty::KEY);
                w.u8(*kind as u8).u16(*code);
                w.finish()
            }
            DeviceMsg::Ack { id, millis } => {
                let mut w = W::new(ty::ACK);
                w.u32(*id).u32(*millis);
                w.finish()
            }
            DeviceMsg::Pong { nonce } => {
                let mut w = W::new(ty::PONG);
                w.u32(*nonce);
                w.finish()
            }
            DeviceMsg::Log { text } => {
                let mut w = W::new(ty::LOG);
                w.str(text);
                w.finish()
            }
        }
    }

    pub fn decode(ty: u8, payload: &[u8]) -> Result<Self> {
        let mut r = R(payload);
        Ok(match ty {
            ty::INFO => DeviceMsg::Info(DeviceInfo {
                width: r.u16()?,
                height: r.u16()?,
                dpi: r.u16()?,
                depth: r.u8()?,
                orientation: r.u8()?,
                battery: r.u8()?,
                model: r.str()?,
                firmware: r.str()?,
                agent_version: r.str()?,
            }),
            ty::TOUCH => DeviceMsg::Touch {
                kind: TouchKind::from_u8(r.u8()?)?,
                x: r.i16()?,
                y: r.i16()?,
            },
            ty::KEY => DeviceMsg::Key { kind: KeyKind::from_u8(r.u8()?)?, code: r.u16()? },
            ty::ACK => DeviceMsg::Ack { id: r.u32()?, millis: r.u32()? },
            ty::PONG => DeviceMsg::Pong { nonce: r.u32()? },
            ty::LOG => DeviceMsg::Log { text: r.str()? },
            other => return Err(ProtoError::UnknownType(other)),
        })
    }

    pub fn read_from<Rd: Read>(r: &mut Rd) -> io::Result<Self> {
        let (ty, payload) = read_raw(r)?;
        Ok(Self::decode(ty, &payload)?)
    }
}

/// Parse a discovery beacon, returning `(tcp_port, model)`.
pub fn parse_beacon(data: &[u8]) -> Option<(u16, String)> {
    let s = std::str::from_utf8(data).ok()?;
    let mut it = s.splitn(3, ' ');
    if it.next()? != BEACON_PREFIX {
        return None;
    }
    let port = it.next()?.parse().ok()?;
    Some((port, it.next().unwrap_or("").trim().to_string()))
}

pub fn make_beacon(port: u16, model: &str) -> Vec<u8> {
    format!("{BEACON_PREFIX} {port} {model}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_host(m: HostMsg) {
        let bytes = m.encode();
        let back = HostMsg::read_from(&mut bytes.as_slice()).unwrap();
        assert_eq!(m, back);
    }

    fn roundtrip_dev(m: DeviceMsg) {
        let bytes = m.encode();
        let back = DeviceMsg::read_from(&mut bytes.as_slice()).unwrap();
        assert_eq!(m, back);
    }

    #[test]
    fn host_messages_roundtrip() {
        let gray: Vec<u8> = (0..(13 * 7)).map(|i| (i * 37 % 256) as u8).collect();
        for format in [PixelFormat::Gray8, PixelFormat::Gray4, PixelFormat::Mono1] {
            let data = pack(format, 13, 7, &gray);
            roundtrip_host(HostMsg::Frame(Frame {
                id: 42,
                x: 3,
                y: 900,
                w: 13,
                h: 7,
                format,
                update: Update::Partial,
                data,
            }));
        }
        // Highly compressible frame exercises the deflate path.
        roundtrip_host(HostMsg::Frame(Frame {
            id: 1,
            x: 0,
            y: 0,
            w: 825,
            h: 1200,
            format: PixelFormat::Gray4,
            update: Update::Full,
            data: vec![0xff; row_bytes(PixelFormat::Gray4, 825) * 1200],
        }));
        roundtrip_host(HostMsg::Clear { update: Update::Full });
        roundtrip_host(HostMsg::Refresh { update: Update::A2 });
        roundtrip_host(HostMsg::Ping { nonce: 0xdead_beef });
        roundtrip_host(HostMsg::SetOrientation { orientation: 2 });
        roundtrip_host(HostMsg::GetInfo);
        roundtrip_host(HostMsg::Quit);
    }

    #[test]
    fn device_messages_roundtrip() {
        roundtrip_dev(DeviceMsg::Info(DeviceInfo {
            width: 825,
            height: 1200,
            dpi: 150,
            depth: 8,
            orientation: 0,
            battery: 77,
            model: "PocketBook InkPad Lite".into(),
            firmware: "U970.6.5.1".into(),
            agent_version: "0.1.0".into(),
        }));
        roundtrip_dev(DeviceMsg::Touch { kind: TouchKind::Move, x: -1, y: 1199 });
        roundtrip_dev(DeviceMsg::Key { kind: KeyKind::Repeat, code: 0x17 });
        roundtrip_dev(DeviceMsg::Ack { id: 9, millis: 250 });
        roundtrip_dev(DeviceMsg::Pong { nonce: 5 });
        roundtrip_dev(DeviceMsg::Log { text: "héllo".into() });
    }

    #[test]
    fn rejects_garbage() {
        let mut bytes = HostMsg::Ping { nonce: 1 }.encode();
        bytes[0] = b'X';
        assert!(HostMsg::read_from(&mut bytes.as_slice()).is_err());

        let mut bytes = HostMsg::Ping { nonce: 1 }.encode();
        bytes[5] = 0x7e;
        assert!(HostMsg::read_from(&mut bytes.as_slice()).is_err());

        // Frame whose declared size does not match w*h.
        let mut bytes = HostMsg::Frame(Frame {
            id: 0,
            x: 0,
            y: 0,
            w: 2,
            h: 2,
            format: PixelFormat::Gray8,
            update: Update::None,
            data: vec![1, 2, 3, 4],
        })
        .encode();
        bytes[HEADER_LEN + 8] = 3; // w = 3 (after id u32, x u16, y u16)
        assert!(HostMsg::read_from(&mut bytes.as_slice()).is_err());
    }

    #[test]
    fn beacon_roundtrip() {
        let b = make_beacon(8970, "PB970");
        assert_eq!(parse_beacon(&b), Some((8970, "PB970".to_string())));
        assert_eq!(parse_beacon(b"hello"), None);
    }
}
