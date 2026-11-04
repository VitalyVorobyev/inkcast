//! Image → e-ink pipeline: orient, fit, tone-map, quantize/dither.

use image::{imageops, imageops::FilterType, DynamicImage, GrayImage, Luma};
use pb_protocol::PixelFormat;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    /// Scale to fit entirely, letterboxing with the background.
    #[default]
    Contain,
    /// Scale to fill the screen, cropping the overflow.
    Cover,
    /// Scale to exactly the screen size, ignoring aspect ratio.
    Stretch,
    /// No scaling; center (and crop if larger).
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
pub enum Rotate {
    /// Rotate 90° when the image and screen orientation differ.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "0")]
    #[value(name = "0")]
    R0,
    #[serde(rename = "90")]
    #[value(name = "90")]
    R90,
    #[serde(rename = "180")]
    #[value(name = "180")]
    R180,
    #[serde(rename = "270")]
    #[value(name = "270")]
    R270,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Dither {
    /// Floyd–Steinberg error diffusion: best for photos.
    #[default]
    #[value(name = "fs")]
    #[serde(alias = "fs")]
    Floyd,
    /// Atkinson error diffusion: crisper, higher contrast.
    Atkinson,
    /// 8×8 Bayer ordered dithering: stable for animation / live updates.
    Ordered,
    /// Plain nearest-level quantization: best for text and line art.
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderOpts {
    pub fit: Fit,
    pub rotate: Rotate,
    pub dither: Dither,
    /// Number of gray levels: 2, 4 or 16.
    pub levels: u8,
    /// >1 brightens midtones, <1 darkens.
    pub gamma: f32,
    /// 1.0 = unchanged.
    pub contrast: f32,
    /// -1.0..=1.0, 0 = unchanged.
    pub brightness: f32,
    pub invert: bool,
    /// Background / letterbox gray value.
    pub background: u8,
}

impl Default for RenderOpts {
    fn default() -> Self {
        Self {
            fit: Fit::Contain,
            rotate: Rotate::Auto,
            dither: Dither::Floyd,
            levels: 16,
            gamma: 1.0,
            contrast: 1.0,
            brightness: 0.0,
            invert: false,
            background: 255,
        }
    }
}

impl RenderOpts {
    pub fn levels(&self) -> u8 {
        match self.levels {
            0..=2 => 2,
            3..=4 => 4,
            _ => 16,
        }
    }
}

/// Wire format that losslessly carries an image quantized to `levels`.
pub fn format_for_levels(levels: u8) -> PixelFormat {
    if levels <= 2 {
        PixelFormat::Mono1
    } else {
        PixelFormat::Gray4
    }
}

/// Render any image into a `w`×`h` gray image containing only the
/// quantized levels, ready to be packed and sent.
pub fn render(img: &DynamicImage, w: u32, h: u32, o: &RenderOpts) -> GrayImage {
    let img = orient(img, w, h, o.rotate);
    let gray = flatten(&img, o.background);
    let mut canvas = fit(&gray, w, h, o.fit, o.background);
    tone(&mut canvas, o);
    quantize(&mut canvas, o.levels(), o.dither, 0, 0);
    canvas
}

fn orient(img: &DynamicImage, w: u32, h: u32, rotate: Rotate) -> DynamicImage {
    let rotate = match rotate {
        Rotate::Auto => {
            let img_landscape = img.width() > img.height();
            let scr_landscape = w > h;
            if img.width() != img.height() && img_landscape != scr_landscape {
                Rotate::R90
            } else {
                Rotate::R0
            }
        }
        r => r,
    };
    match rotate {
        Rotate::R90 => img.rotate90(),
        Rotate::R180 => img.rotate180(),
        Rotate::R270 => img.rotate270(),
        _ => img.clone(),
    }
}

/// Convert to luma, compositing any alpha over the background.
fn flatten(img: &DynamicImage, bg: u8) -> GrayImage {
    if !img.color().has_alpha() {
        return img.to_luma8();
    }
    let la = img.to_luma_alpha8();
    let mut out = GrayImage::new(la.width(), la.height());
    for (dst, src) in out.pixels_mut().zip(la.pixels()) {
        let a = src.0[1] as u32;
        dst.0[0] = ((src.0[0] as u32 * a + bg as u32 * (255 - a) + 127) / 255) as u8;
    }
    out
}

fn fit(src: &GrayImage, w: u32, h: u32, mode: Fit, bg: u8) -> GrayImage {
    let (sw, sh) = (src.width().max(1) as f64, src.height().max(1) as f64);
    let (tw, th) = match mode {
        Fit::Stretch => (w, h),
        Fit::Center => (src.width(), src.height()),
        Fit::Contain | Fit::Cover => {
            let sx = w as f64 / sw;
            let sy = h as f64 / sh;
            let s = if mode == Fit::Contain { sx.min(sy) } else { sx.max(sy) };
            (((sw * s).round() as u32).max(1), ((sh * s).round() as u32).max(1))
        }
    };
    let scaled = if (tw, th) == (src.width(), src.height()) {
        src.clone()
    } else {
        imageops::resize(src, tw, th, FilterType::Lanczos3)
    };
    let mut canvas = GrayImage::from_pixel(w, h, Luma([bg]));
    let ox = (w as i64 - tw as i64) / 2;
    let oy = (h as i64 - th as i64) / 2;
    imageops::replace(&mut canvas, &scaled, ox, oy);
    canvas
}

fn tone(img: &mut GrayImage, o: &RenderOpts) {
    let identity = o.gamma == 1.0 && o.contrast == 1.0 && o.brightness == 0.0 && !o.invert;
    if identity {
        return;
    }
    let inv_gamma = 1.0 / o.gamma.max(0.05);
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        let mut f = i as f32 / 255.0;
        f = (f - 0.5) * o.contrast + 0.5 + o.brightness;
        f = f.clamp(0.0, 1.0).powf(inv_gamma);
        if o.invert {
            f = 1.0 - f;
        }
        *v = (f * 255.0).round() as u8;
    }
    for p in img.pixels_mut() {
        p.0[0] = lut[p.0[0] as usize];
    }
}

const BAYER8: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// Quantize in place to `levels` evenly spaced gray values.
///
/// `(ox, oy)` is the image's offset on the screen, so that ordered dithering
/// of sub-regions lines up with the rest of the screen.
pub fn quantize(img: &mut GrayImage, levels: u8, dither: Dither, ox: u32, oy: u32) {
    let levels = levels.clamp(2, 16) as i32;
    let step = 255.0 / (levels - 1) as f32;
    let nearest = |v: f32| -> u8 {
        let k = (v / step).round().clamp(0.0, (levels - 1) as f32);
        (k * step).round() as u8
    };
    let (w, h) = (img.width() as usize, img.height() as usize);

    match dither {
        Dither::None => {
            for p in img.pixels_mut() {
                p.0[0] = nearest(p.0[0] as f32);
            }
        }
        Dither::Ordered => {
            for (x, y, p) in img.enumerate_pixels_mut() {
                let t = BAYER8[((y + oy) % 8) as usize][((x + ox) % 8) as usize] as f32;
                let bias = ((t + 0.5) / 64.0 - 0.5) * step;
                p.0[0] = nearest(p.0[0] as f32 + bias);
            }
        }
        Dither::Floyd | Dither::Atkinson => {
            let mut buf: Vec<f32> = img.as_raw().iter().map(|&v| v as f32).collect();
            let taps: &[(isize, isize, f32)] = if dither == Dither::Floyd {
                &[(1, 0, 7.0 / 16.0), (-1, 1, 3.0 / 16.0), (0, 1, 5.0 / 16.0), (1, 1, 1.0 / 16.0)]
            } else {
                &[(1, 0, 0.125), (2, 0, 0.125), (-1, 1, 0.125), (0, 1, 0.125), (1, 1, 0.125), (0, 2, 0.125)]
            };
            let raw = img.as_mut();
            for y in 0..h {
                for x in 0..w {
                    let i = y * w + x;
                    let old = buf[i].clamp(0.0, 255.0);
                    let new = nearest(old);
                    raw[i] = new;
                    let err = old - new as f32;
                    for &(dx, dy, k) in taps {
                        let nx = x as isize + dx;
                        let ny = y + dy as usize;
                        if nx >= 0 && (nx as usize) < w && ny < h {
                            buf[ny * w + nx as usize] += err * k;
                        }
                    }
                }
            }
        }
    }
}

/// Bounding box `(x, y, w, h)` of pixels that differ between two equally sized images.
pub fn diff_rect(a: &GrayImage, b: &GrayImage) -> Option<(u32, u32, u32, u32)> {
    assert_eq!(a.dimensions(), b.dimensions());
    let (w, h) = a.dimensions();
    let (ra, rb) = (a.as_raw(), b.as_raw());
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for y in 0..h {
        let row = (y * w) as usize..((y + 1) * w) as usize;
        let (sa, sb) = (&ra[row.clone()], &rb[row]);
        if sa == sb {
            continue;
        }
        let first = sa.iter().zip(sb).position(|(p, q)| p != q).unwrap() as u32;
        let last = (w as usize - 1 - sa.iter().rev().zip(sb.iter().rev()).position(|(p, q)| p != q).unwrap()) as u32;
        x0 = x0.min(first);
        x1 = x1.max(last);
        y0 = y0.min(y);
        y1 = y1.max(y);
    }
    (x0 != u32::MAX).then(|| (x0, y0, x1 - x0 + 1, y1 - y0 + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn only_levels(img: &GrayImage, levels: u8) -> bool {
        let step = 255.0 / (levels - 1) as f32;
        img.pixels().all(|p| {
            let k = p.0[0] as f32 / step;
            (k - k.round()).abs() < 1e-3
        })
    }

    fn gradient(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageLuma8(GrayImage::from_fn(w, h, |x, _| Luma([(x * 255 / (w - 1)) as u8])))
    }

    #[test]
    fn output_has_screen_size_and_levels() {
        for dither in [Dither::Floyd, Dither::Atkinson, Dither::Ordered, Dither::None] {
            for levels in [2u8, 4, 16] {
                let o = RenderOpts { dither, levels, ..Default::default() };
                let out = render(&gradient(300, 100), 825, 1200, &o);
                assert_eq!(out.dimensions(), (825, 1200));
                assert!(only_levels(&out, levels), "{dither:?} {levels}");
            }
        }
    }

    #[test]
    fn dithering_preserves_mean_brightness() {
        let src = DynamicImage::ImageLuma8(GrayImage::from_pixel(64, 64, Luma([100])));
        for dither in [Dither::Floyd, Dither::Atkinson, Dither::Ordered] {
            let o = RenderOpts { dither, levels: 2, fit: Fit::Stretch, ..Default::default() };
            let out = render(&src, 64, 64, &o);
            let mean = out.pixels().map(|p| p.0[0] as f64).sum::<f64>() / (64.0 * 64.0);
            assert!((mean - 100.0).abs() < 12.0, "{dither:?} mean {mean}");
        }
    }

    #[test]
    fn auto_rotate_and_contain_letterbox() {
        // Landscape black image on portrait screen → rotated, fills width.
        let src = DynamicImage::ImageLuma8(GrayImage::from_pixel(400, 200, Luma([0])));
        let o = RenderOpts { dither: Dither::None, ..Default::default() };
        let out = render(&src, 100, 200, &o);
        assert_eq!(out.get_pixel(50, 100).0[0], 0);
        assert_eq!(out.get_pixel(0, 0).0[0], 0, "rotated image should fill the screen");

        let o = RenderOpts { rotate: Rotate::R0, dither: Dither::None, ..Default::default() };
        let out = render(&src, 100, 200, &o);
        assert_eq!(out.get_pixel(50, 100).0[0], 0);
        assert_eq!(out.get_pixel(50, 10).0[0], 255, "letterbox should be background");
    }

    #[test]
    fn diff_rect_finds_bbox() {
        let a = GrayImage::from_pixel(50, 40, Luma([255]));
        let mut b = a.clone();
        assert_eq!(diff_rect(&a, &b), None);
        b.put_pixel(10, 5, Luma([0]));
        b.put_pixel(30, 20, Luma([0]));
        assert_eq!(diff_rect(&a, &b), Some((10, 5, 21, 16)));
        b.put_pixel(49, 39, Luma([0]));
        assert_eq!(diff_rect(&a, &b), Some((10, 5, 40, 35)));
    }
}
