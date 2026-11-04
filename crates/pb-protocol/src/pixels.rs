//! Packing between 8-bit grayscale and the wire pixel formats.

use crate::PixelFormat;

/// Bytes per packed row of `w` pixels.
pub fn row_bytes(format: PixelFormat, w: usize) -> usize {
    match format {
        PixelFormat::Gray8 => w,
        PixelFormat::Gray4 => w.div_ceil(2),
        PixelFormat::Mono1 => w.div_ceil(8),
    }
}

/// Map an 8-bit gray value to a 4-bit level (0..=15) with rounding.
#[inline]
pub fn to_gray4(g: u8) -> u8 {
    ((g as u16 * 15 + 127) / 255) as u8
}

/// Pack `w*h` 8-bit gray pixels into `format`.
pub fn pack(format: PixelFormat, w: usize, h: usize, gray: &[u8]) -> Vec<u8> {
    assert_eq!(gray.len(), w * h, "gray buffer size mismatch");
    let rb = row_bytes(format, w);
    match format {
        PixelFormat::Gray8 => gray.to_vec(),
        PixelFormat::Gray4 => {
            let mut out = vec![0u8; rb * h];
            for (row, dst) in gray.chunks_exact(w).zip(out.chunks_exact_mut(rb)) {
                for (i, px) in row.chunks(2).enumerate() {
                    let hi = to_gray4(px[0]);
                    let lo = px.get(1).map_or(0, |&g| to_gray4(g));
                    dst[i] = (hi << 4) | lo;
                }
            }
            out
        }
        PixelFormat::Mono1 => {
            let mut out = vec![0u8; rb * h];
            for (row, dst) in gray.chunks_exact(w).zip(out.chunks_exact_mut(rb)) {
                for (x, &g) in row.iter().enumerate() {
                    if g >= 128 {
                        dst[x / 8] |= 0x80 >> (x % 8);
                    }
                }
            }
            out
        }
    }
}

/// Unpack `format` data into `w*h` 8-bit gray pixels.
pub fn unpack(format: PixelFormat, w: usize, h: usize, data: &[u8]) -> Vec<u8> {
    let rb = row_bytes(format, w);
    assert!(data.len() >= rb * h, "packed buffer too small");
    let mut out = vec![0u8; w * h];
    match format {
        PixelFormat::Gray8 => out.copy_from_slice(&data[..w * h]),
        PixelFormat::Gray4 => {
            for (src, dst) in data.chunks_exact(rb).zip(out.chunks_exact_mut(w)) {
                for (x, d) in dst.iter_mut().enumerate() {
                    let b = src[x / 2];
                    let n = if x % 2 == 0 { b >> 4 } else { b & 0x0f };
                    *d = n * 17;
                }
            }
        }
        PixelFormat::Mono1 => {
            for (src, dst) in data.chunks_exact(rb).zip(out.chunks_exact_mut(w)) {
                for (x, d) in dst.iter_mut().enumerate() {
                    *d = if src[x / 8] & (0x80 >> (x % 8)) != 0 { 255 } else { 0 };
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gray4_levels_roundtrip_exactly() {
        let levels: Vec<u8> = (0..16).map(|k| k * 17).collect();
        let w = 5; // odd width exercises row padding
        let gray: Vec<u8> = (0..w * 4).map(|i| levels[i % 16]).collect();
        let packed = pack(PixelFormat::Gray4, w, 4, &gray);
        assert_eq!(packed.len(), 3 * 4);
        assert_eq!(unpack(PixelFormat::Gray4, w, 4, &packed), gray);
    }

    #[test]
    fn mono_threshold_and_padding() {
        let gray = [0u8, 255, 127, 128, 10, 200, 0, 0, 255, 255];
        let packed = pack(PixelFormat::Mono1, 10, 1, &gray);
        assert_eq!(packed, vec![0b0101_0100, 0b1100_0000]);
        assert_eq!(
            unpack(PixelFormat::Mono1, 10, 1, &packed),
            vec![0, 255, 0, 255, 0, 255, 0, 0, 255, 255]
        );
    }

    #[test]
    fn gray8_identity() {
        let gray: Vec<u8> = (0..=255).collect();
        assert_eq!(unpack(PixelFormat::Gray8, 16, 16, &pack(PixelFormat::Gray8, 16, 16, &gray)), gray);
    }

    #[test]
    fn to_gray4_rounding() {
        assert_eq!(to_gray4(0), 0);
        assert_eq!(to_gray4(8), 0);
        assert_eq!(to_gray4(9), 1);
        assert_eq!(to_gray4(255), 15);
        assert_eq!(to_gray4(136), 8);
    }
}
