//! Post-inpaint low-frequency colour/illumination match (P2-048, ADR-0110).
//!
//! LaMa and the Telea fallback fill the hole with plausible pixels, but the
//! fill's tone can sit visibly apart from its surroundings — a grey patch on
//! a warm wall, a too-bright strip on a gradient. This pass corrects only
//! the LOW FREQUENCY of the fill: the per-channel mean and standard
//! deviation of the filled region are matched to the same statistics of the
//! surrounding ring, in CIE L\*a\*b\* (a perceptually near-uniform space, so
//! the L channel carries tone and a/b carry hue). The detail the inpainter
//! produced is preserved — only its DC level and gain move.
//!
//! Rules, all pinned by the golden tests below:
//! - Only inside-mask pixels change. Outside-mask pixels are copied
//!   bit-exact (the quality-policy §1 rule, the P2-045 composite rule).
//! - The reference is the RING: unmasked pixels within `ring_width_px` of
//!   the mask (Chebyshev distance, two-pass transform). No ground truth is
//!   needed, so the pass runs in production, not just in tests.
//! - Gain is clamped to `[min_gain, max_gain]` and forced to 1.0 when
//!   either side's stddev is below `min_stddev` (a flat ring must never
//!   amplify a textured fill, and a flat fill must never be stretched).
//! - Empty mask or empty ring (full mask) is a no-op returning the input
//!   unchanged — there is nothing to match, or nothing to match against.
//! - Deterministic (FR-D-06): fixed march order, fixed arithmetic, no RNG,
//!   single-threaded — a double run is bit-identical.
//!
//! No caller yet: the pass is the seam the quality-policy §4 auto-retry
//! flow ("hi-res tiled LaMa + wider feather + color-match pass") and
//! P2-052's backend selection will call. The P2-003–P2-021 parse-only
//! precedent — function + tests, no wiring — keeps this ticket's commit
//! the verified tree.

use image::{GrayImage, Rgb, RgbImage};
use thiserror::Error;

/// Pixels at or above this mask value count as filled/masked.
const MASK_THRESHOLD: u8 = 128;

/// D65 white point for the sRGB → XYZ matrix.
const XN: f32 = 0.95047;
const YN: f32 = 1.0;
const ZN: f32 = 1.08883;

/// The Lab `f(t)` knee: `delta = 6/29`, `delta^3 ≈ 0.008856`.
const DELTA: f32 = 6.0 / 29.0;

/// Errors from the colour-match pass. Typed, no panics.
#[derive(Debug, Error)]
pub enum ColorMatchError {
    /// Either image has a zero dimension.
    #[error("empty image ({width}x{height})")]
    EmptyImage { width: u32, height: u32 },
    /// Image and mask dimensions differ.
    #[error("shape mismatch: image {iw}x{ih}, mask {mw}x{mh}")]
    ShapeMismatch { iw: u32, ih: u32, mw: u32, mh: u32 },
    /// A config field is out of its validated range.
    #[error("invalid color-match config: {0}")]
    InvalidConfig(&'static str),
}

/// Configuration for [`match_color`]. All fields validated, fail closed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorMatchConfig {
    /// Ring width in pixels around the mask (Chebyshev distance).
    pub ring_width_px: u32,
    /// Below this stddev (Lab units) a channel's gain is forced to 1.0.
    pub min_stddev: f32,
    /// Lower clamp on the per-channel gain.
    pub min_gain: f32,
    /// Upper clamp on the per-channel gain.
    pub max_gain: f32,
}

impl Default for ColorMatchConfig {
    fn default() -> Self {
        Self {
            ring_width_px: 16,
            min_stddev: 1.0,
            min_gain: 0.25,
            max_gain: 4.0,
        }
    }
}

impl ColorMatchConfig {
    /// Validate every field; fail closed on the first bad one.
    pub fn validate(&self) -> Result<(), ColorMatchError> {
        if self.ring_width_px == 0 {
            return Err(ColorMatchError::InvalidConfig("ring_width_px must be > 0"));
        }
        if !self.min_stddev.is_finite() || self.min_stddev < 0.0 {
            return Err(ColorMatchError::InvalidConfig(
                "min_stddev must be finite and >= 0",
            ));
        }
        if !self.min_gain.is_finite() || self.min_gain <= 0.0 || self.min_gain > 1.0 {
            return Err(ColorMatchError::InvalidConfig(
                "min_gain must be finite and in (0, 1]",
            ));
        }
        if !self.max_gain.is_finite() || self.max_gain < 1.0 {
            return Err(ColorMatchError::InvalidConfig(
                "max_gain must be finite and >= 1",
            ));
        }
        Ok(())
    }
}

/// sRGB (u8) → CIE L\*a\*b\* (D65). L in [0, 100], a/b roughly [-128, 127].
pub fn rgb_to_lab(r: u8, g: u8, b: u8) -> [f32; 3] {
    fn to_linear(c: u8) -> f32 {
        let c = c as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    let (r, g, b) = (to_linear(r), to_linear(g), to_linear(b));
    let x = 0.4124564 * r + 0.3575761 * g + 0.1804375 * b;
    let y = 0.2126729 * r + 0.7151522 * g + 0.0721750 * b;
    let z = 0.0193339 * r + 0.119192 * g + 0.9503041 * b;
    fn f(t: f32) -> f32 {
        if t > DELTA * DELTA * DELTA {
            t.cbrt()
        } else {
            t / (3.0 * DELTA * DELTA) + 4.0 / 29.0
        }
    }
    let fx = f(x / XN);
    let fy = f(y / YN);
    let fz = f(z / ZN);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// CIE L\*a\*b\* (D65) → sRGB (u8). Out-of-gamut values clamp; the
/// round-trip of an in-gamut colour is within ±2 levels (see test).
pub fn lab_to_rgb(l: f32, a: f32, b: f32) -> [u8; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    fn finv(f: f32) -> f32 {
        if f > DELTA {
            f * f * f
        } else {
            3.0 * DELTA * DELTA * (f - 4.0 / 29.0)
        }
    }
    let x = finv(fx) * XN;
    let y = finv(fy) * YN;
    let z = finv(fz) * ZN;
    let r = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
    let g = -0.969266 * x + 1.8760108 * y + 0.0415560 * z;
    let bl = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;
    fn to_srgb(c: f32) -> u8 {
        let c = if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        };
        (c * 255.0).round().clamp(0.0, 255.0) as u8
    }
    [to_srgb(r), to_srgb(g), to_srgb(bl)]
}

/// Chebyshev distance (in pixels) from each pixel to the nearest masked
/// pixel: 0 inside the mask, 1 on its border, and so on. Two-pass
/// chamfer transform, O(W*H), no allocation beyond the distance map.
fn distance_to_mask(mask: &GrayImage) -> Vec<u32> {
    let (w, h) = mask.dimensions();
    let (w, h) = (w as usize, h as usize);
    const INF: u32 = u32::MAX / 2;
    let mut dist = vec![INF; w * h];
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x as u32, y as u32)[0] >= MASK_THRESHOLD {
                dist[y * w + x] = 0;
            }
        }
    }
    // Forward pass: left, up, up-left, up-right.
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let mut d = dist[i];
            if x > 0 {
                d = d.min(dist[i - 1].saturating_add(1));
            }
            if y > 0 {
                d = d.min(dist[i - w].saturating_add(1));
                if x > 0 {
                    d = d.min(dist[i - w - 1].saturating_add(1));
                }
                if x + 1 < w {
                    d = d.min(dist[i - w + 1].saturating_add(1));
                }
            }
            dist[i] = d;
        }
    }
    // Backward pass: right, down, down-left, down-right.
    for y in (0..h).rev() {
        for x in (0..w).rev() {
            let i = y * w + x;
            let mut d = dist[i];
            if x + 1 < w {
                d = d.min(dist[i + 1].saturating_add(1));
            }
            if y + 1 < h {
                d = d.min(dist[i + w].saturating_add(1));
                if x > 0 {
                    d = d.min(dist[i + w - 1].saturating_add(1));
                }
                if x + 1 < w {
                    d = d.min(dist[i + w + 1].saturating_add(1));
                }
            }
            dist[i] = d;
        }
    }
    dist
}

/// Per-channel (mean, stddev) of the Lab values at the given pixels.
fn lab_stats(image: &RgbImage, pixels: &[(u32, u32)]) -> ([f64; 3], [f64; 3]) {
    let mut sum = [0.0f64; 3];
    let mut sum_sq = [0.0f64; 3];
    for &(x, y) in pixels {
        let px = image.get_pixel(x, y);
        let lab = rgb_to_lab(px[0], px[1], px[2]);
        for c in 0..3 {
            let v = lab[c] as f64;
            sum[c] += v;
            sum_sq[c] += v * v;
        }
    }
    let n = pixels.len() as f64;
    let mut mean = [0.0f64; 3];
    let mut std = [0.0f64; 3];
    for c in 0..3 {
        mean[c] = sum[c] / n;
        let var = (sum_sq[c] / n - mean[c] * mean[c]).max(0.0);
        std[c] = var.sqrt();
    }
    (mean, std)
}

/// Match the low-frequency tone of the filled (masked) region to its
/// surrounding ring, in CIE L\*a\*b\*: per channel, `new = gain * old +
/// shift` with `gain = ring_std / fill_std` (clamped, or 1.0 when either
/// stddev is below `config.min_stddev`) and `shift = ring_mean - gain *
/// fill_mean`. Only inside-mask pixels change; outside-mask pixels are
/// copied bit-exact. An empty mask or an empty ring returns the input
/// unchanged — there is nothing to match, or nothing to match against.
pub fn match_color(
    image: &RgbImage,
    mask: &GrayImage,
    config: &ColorMatchConfig,
) -> Result<RgbImage, ColorMatchError> {
    config.validate()?;
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return Err(ColorMatchError::EmptyImage {
            width: w,
            height: h,
        });
    }
    if mask.dimensions() != (w, h) {
        return Err(ColorMatchError::ShapeMismatch {
            iw: w,
            ih: h,
            mw: mask.width(),
            mh: mask.height(),
        });
    }
    let dist = distance_to_mask(mask);
    let ring_w = config.ring_width_px;
    let mut filled: Vec<(u32, u32)> = Vec::new();
    let mut ring: Vec<(u32, u32)> = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let d = dist[(y * w + x) as usize];
            if d == 0 {
                filled.push((x, y));
            } else if d <= ring_w {
                ring.push((x, y));
            }
        }
    }
    // Nothing to match, or nothing to match against: identity.
    if filled.is_empty() || ring.is_empty() {
        return Ok(image.clone());
    }
    let (fill_mean, fill_std) = lab_stats(image, &filled);
    let (ring_mean, ring_std) = lab_stats(image, &ring);
    let mut gain = [1.0f64; 3];
    let mut shift = [0.0f64; 3];
    for c in 0..3 {
        if fill_std[c] >= config.min_stddev as f64 && ring_std[c] >= config.min_stddev as f64 {
            gain[c] =
                (ring_std[c] / fill_std[c]).clamp(config.min_gain as f64, config.max_gain as f64);
        }
        shift[c] = ring_mean[c] - gain[c] * fill_mean[c];
    }
    let mut out = image.clone();
    for &(x, y) in &filled {
        let px = image.get_pixel(x, y);
        let lab = rgb_to_lab(px[0], px[1], px[2]);
        let mut fixed = [0.0f32; 3];
        for c in 0..3 {
            fixed[c] = (gain[c] * lab[c] as f64 + shift[c]) as f32;
        }
        let rgb = lab_to_rgb(fixed[0], fixed[1], fixed[2]);
        out.put_pixel(x, y, Rgb(rgb));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma, RgbImage};

    fn gray_image(w: u32, h: u32, v: u8) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        for px in img.pixels_mut() {
            *px = Rgb([v, v, v]);
        }
        img
    }

    fn rect_mask(w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> GrayImage {
        let mut mask = GrayImage::new(w, h);
        for y in y0..y1 {
            for x in x0..x1 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        mask
    }

    /// Mean L of the masked region, for the tone assertions.
    fn masked_mean_l(image: &RgbImage, mask: &GrayImage) -> f64 {
        let mut sum = 0.0f64;
        let mut n = 0u64;
        for (x, y, px) in image.enumerate_pixels() {
            if mask.get_pixel(x, y)[0] >= MASK_THRESHOLD {
                sum += rgb_to_lab(px[0], px[1], px[2])[0] as f64;
                n += 1;
            }
        }
        sum / n as f64
    }

    /// Stddev of L over the ring (unmasked pixels within 16 px of the
    /// mask) — the same reference `match_color` uses.
    fn ring_std_l(image: &RgbImage, mask: &GrayImage) -> f64 {
        let (w, h) = image.dimensions();
        let dist = distance_to_mask(mask);
        let mut sum = 0.0f64;
        let mut sum_sq = 0.0f64;
        let mut n = 0u64;
        for y in 0..h {
            for x in 0..w {
                let d = dist[(y * w + x) as usize];
                if (1..=16).contains(&d) {
                    let px = image.get_pixel(x, y);
                    let v = rgb_to_lab(px[0], px[1], px[2])[0] as f64;
                    sum += v;
                    sum_sq += v * v;
                    n += 1;
                }
            }
        }
        let mean = sum / n as f64;
        (sum_sq / n as f64 - mean * mean).max(0.0).sqrt()
    }

    /// Stddev of L over the masked region.
    fn masked_std_l(image: &RgbImage, mask: &GrayImage) -> f64 {
        let mut sum = 0.0f64;
        let mut sum_sq = 0.0f64;
        let mut n = 0u64;
        for (x, y, px) in image.enumerate_pixels() {
            if mask.get_pixel(x, y)[0] < MASK_THRESHOLD {
                continue;
            }
            let v = rgb_to_lab(px[0], px[1], px[2])[0] as f64;
            sum += v;
            sum_sq += v * v;
            n += 1;
        }
        let mean = sum / n as f64;
        (sum_sq / n as f64 - mean * mean).max(0.0).sqrt()
    }

    /// A stationary textured image: values in [96, 160] from a
    /// deterministic pattern, so any window — fill or ring — has the
    /// same distribution. (A gradient would NOT do: its std depends
    /// on the window size, so the ring's std is legitimately larger
    /// than the hole's and a global std match would over-correct.
    /// On smooth gradients the mean leg carries the correction and
    /// the gain leg stays conservative — ADR-0110 §7.)
    fn textured_image(w: u32, h: u32) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = (128 + ((x * 7 + y * 13) % 64) as i32 - 32) as u8;
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        img
    }

    #[test]
    fn config_validation_rejects_bad_fields() {
        let mut cfg = ColorMatchConfig::default();
        cfg.validate().expect("default is valid");
        cfg.ring_width_px = 0;
        assert!(matches!(
            cfg.validate(),
            Err(ColorMatchError::InvalidConfig(_))
        ));
        cfg = ColorMatchConfig::default();
        cfg.min_stddev = -1.0;
        assert!(matches!(
            cfg.validate(),
            Err(ColorMatchError::InvalidConfig(_))
        ));
        cfg.min_stddev = f32::NAN;
        assert!(matches!(
            cfg.validate(),
            Err(ColorMatchError::InvalidConfig(_))
        ));
        cfg = ColorMatchConfig::default();
        cfg.min_gain = 0.0;
        assert!(matches!(
            cfg.validate(),
            Err(ColorMatchError::InvalidConfig(_))
        ));
        cfg.min_gain = 1.5;
        assert!(matches!(
            cfg.validate(),
            Err(ColorMatchError::InvalidConfig(_))
        ));
        cfg = ColorMatchConfig::default();
        cfg.max_gain = 0.5;
        assert!(matches!(
            cfg.validate(),
            Err(ColorMatchError::InvalidConfig(_))
        ));
        cfg.max_gain = f32::INFINITY;
        assert!(matches!(
            cfg.validate(),
            Err(ColorMatchError::InvalidConfig(_))
        ));
    }

    #[test]
    fn lab_known_values() {
        // White / black / pure red, CIE L*a*b* (D65), tolerance ±0.6.
        let white = rgb_to_lab(255, 255, 255);
        assert!((white[0] - 100.0).abs() < 0.6, "white L {white:?}");
        assert!(white[1].abs() < 0.6, "white a {white:?}");
        assert!(white[2].abs() < 0.6, "white b {white:?}");
        let black = rgb_to_lab(0, 0, 0);
        assert!(black[0].abs() < 0.6, "black L {black:?}");
        assert!(black[1].abs() < 0.6, "black a {black:?}");
        assert!(black[2].abs() < 0.6, "black b {black:?}");
        let red = rgb_to_lab(255, 0, 0);
        assert!((red[0] - 53.24).abs() < 0.6, "red L {red:?}");
        assert!((red[1] - 80.09).abs() < 0.6, "red a {red:?}");
        assert!((red[2] - 67.20).abs() < 0.6, "red b {red:?}");
    }

    #[test]
    fn lab_roundtrip_within_two_levels() {
        // In-gamut colours survive sRGB -> Lab -> sRGB within ±2 levels.
        for (r, g, b) in [
            (0, 0, 0),
            (255, 255, 255),
            (128, 128, 128),
            (200, 30, 90),
            (20, 140, 220),
            (240, 200, 60),
            (90, 180, 90),
        ] {
            let lab = rgb_to_lab(r, g, b);
            let back = lab_to_rgb(lab[0], lab[1], lab[2]);
            for (c, orig) in [(back[0], r), (back[1], g), (back[2], b)] {
                assert!(
                    (c as i32 - orig as i32).abs() <= 2,
                    "roundtrip ({r},{g},{b}) -> {back:?} drifts > 2 levels"
                );
            }
        }
    }

    /// Golden tone-shift case 1 (the AC): a flat grey background with a
    /// filled patch 32 levels too bright — after the match the patch's
    /// mean L sits within 1.5 of the ring's mean L.
    #[test]
    fn dc_shift_case_recovers_ring_mean() {
        let mut img = gray_image(128, 128, 128);
        let mask = rect_mask(128, 128, 54, 54, 74, 74);
        for y in 54..74 {
            for x in 54..74 {
                img.put_pixel(x, y, Rgb([160, 160, 160]));
            }
        }
        let ring_mean_before = {
            // Mean L of the ring (unmasked, within 16 px of the mask).
            let dist = distance_to_mask(&mask);
            let mut sum = 0.0f64;
            let mut n = 0u64;
            for y in 0..128 {
                for x in 0..128 {
                    let d = dist[(y * 128 + x) as usize];
                    if (1..=16).contains(&d) {
                        let px = img.get_pixel(x, y);
                        sum += rgb_to_lab(px[0], px[1], px[2])[0] as f64;
                        n += 1;
                    }
                }
            }
            sum / n as f64
        };
        let out = match_color(&img, &mask, &ColorMatchConfig::default()).expect("match");
        let fill_mean = masked_mean_l(&out, &mask);
        eprintln!(
            "dc-shift: ring mean L {ring_mean_before:.2}, filled mean L after {fill_mean:.2}"
        );
        assert!(
            (fill_mean - ring_mean_before).abs() < 1.5,
            "filled mean L {fill_mean:.2} not within 1.5 of ring mean {ring_mean_before:.2}"
        );
        // Outside the mask: bit-exact.
        for (x, y, px) in img.enumerate_pixels() {
            if mask.get_pixel(x, y)[0] < MASK_THRESHOLD {
                assert_eq!(out.get_pixel(x, y), px, "unmasked ({x},{y}) changed");
            }
        }
    }

    /// Golden tone-shift case 2 (the AC): a stationary textured
    /// background with a filled patch whose contrast is squashed to
    /// half — after the match the patch's L stddev is within 20% of
    /// the ring's (the same-distribution reference the pass uses).
    #[test]
    fn gain_case_recovers_ring_std() {
        let mut img = textured_image(128, 128);
        let mask = rect_mask(128, 128, 54, 44, 74, 84);
        // Squash the patch toward its own mean: half the contrast.
        let mut sum = 0.0f64;
        let mut n = 0u64;
        for y in 44..84 {
            for x in 54..74 {
                sum += img.get_pixel(x, y)[0] as f64;
                n += 1;
            }
        }
        let mean = sum / n as f64;
        for y in 44..84 {
            for x in 54..74 {
                let v = img.get_pixel(x, y)[0] as f64;
                let squashed = (mean + 0.5 * (v - mean)).round().clamp(0.0, 255.0) as u8;
                img.put_pixel(x, y, Rgb([squashed, squashed, squashed]));
            }
        }
        let ring_std = ring_std_l(&img, &mask);
        let out = match_color(&img, &mask, &ColorMatchConfig::default()).expect("match");
        let fill_std = masked_std_l(&out, &mask);
        eprintln!("gain: ring L std {ring_std:.2}, filled L std after {fill_std:.2}");
        assert!(
            (fill_std - ring_std).abs() / ring_std < 0.20,
            "filled L std {fill_std:.2} not within 20% of ring {ring_std:.2}"
        );
    }

    /// A fill that already matches its ring comes back within ±3 levels
    /// inside the mask (the Lab round-trip plus a near-unity affine on
    /// a stationary texture — no tone shift invented).
    #[test]
    fn already_matched_fill_is_near_identity() {
        let img = textured_image(96, 96);
        let mask = rect_mask(96, 96, 38, 38, 58, 58);
        let out = match_color(&img, &mask, &ColorMatchConfig::default()).expect("match");
        for y in 38..58 {
            for x in 38..58 {
                for c in 0..3 {
                    let d = (out.get_pixel(x, y)[c] as i32 - img.get_pixel(x, y)[c] as i32).abs();
                    assert!(d <= 3, "matched fill drifted {d} levels at ({x},{y})");
                }
            }
        }
    }

    /// Outside-mask bit-exactness on a patterned image + irregular mask.
    #[test]
    fn outside_mask_bit_exact_on_pattern() {
        let mut img = RgbImage::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                let v = ((x * 7 + y * 13) % 256) as u8;
                img.put_pixel(x, y, Rgb([v, 255 - v, v / 2]));
            }
        }
        let mut mask = GrayImage::new(64, 64);
        // Irregular mask: a disk + a stray corner block.
        for y in 0..64 {
            for x in 0..64 {
                let dx = x as i32 - 32;
                let dy = y as i32 - 32;
                if dx * dx + dy * dy < 100 || (x < 6 && y < 6) {
                    mask.put_pixel(x, y, Luma([255]));
                }
            }
        }
        // Shift the filled region so the match has work to do.
        let mut shifted = img.clone();
        for y in 0..64 {
            for x in 0..64 {
                if mask.get_pixel(x, y)[0] >= MASK_THRESHOLD {
                    let px = shifted.get_pixel(x, y);
                    shifted.put_pixel(
                        x,
                        y,
                        Rgb([
                            px[0].saturating_add(30),
                            px[1].saturating_add(30),
                            px[2].saturating_add(30),
                        ]),
                    );
                }
            }
        }
        let out = match_color(&shifted, &mask, &ColorMatchConfig::default()).expect("match");
        for (x, y, px) in shifted.enumerate_pixels() {
            if mask.get_pixel(x, y)[0] < MASK_THRESHOLD {
                assert_eq!(out.get_pixel(x, y), px, "unmasked ({x},{y}) changed");
            }
        }
    }

    /// Full mask: no ring exists, so the pass is a no-op.
    #[test]
    fn empty_ring_returns_unchanged() {
        let img = gray_image(32, 32, 90);
        let mask = rect_mask(32, 32, 0, 0, 32, 32);
        let out = match_color(&img, &mask, &ColorMatchConfig::default()).expect("match");
        assert_eq!(out, img, "full mask must return the input unchanged");
    }

    /// Empty mask: nothing was inpainted, so the pass is a no-op.
    #[test]
    fn empty_mask_returns_unchanged() {
        let img = gray_image(32, 32, 90);
        let mask = GrayImage::new(32, 32);
        let out = match_color(&img, &mask, &ColorMatchConfig::default()).expect("match");
        assert_eq!(out, img, "empty mask must return the input unchanged");
    }

    /// A perfectly flat ring (std 0) must not amplify a textured fill:
    /// gain is forced to 1.0, only the mean moves, and the fill's std
    /// stays within 10% of what it was.
    #[test]
    fn flat_ring_means_no_gain_blowup() {
        let mut img = gray_image(96, 96, 128);
        let mask = rect_mask(96, 96, 38, 38, 58, 58);
        for y in 38..58 {
            for x in 38..58 {
                let v = ((x * 11 + y * 7) % 64 + 96) as u8;
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let fill_std_before = masked_std_l(&img, &mask);
        let out = match_color(&img, &mask, &ColorMatchConfig::default()).expect("match");
        let fill_std_after = masked_std_l(&out, &mask);
        eprintln!("flat-ring: fill L std before {fill_std_before:.2}, after {fill_std_after:.2}");
        assert!(
            (fill_std_after - fill_std_before).abs() / fill_std_before < 0.10,
            "flat ring amplified the fill std {fill_std_before:.2} -> {fill_std_after:.2}"
        );
    }

    /// Determinism (FR-D-06): two runs on the same input are
    /// bit-identical.
    #[test]
    fn determinism_double_run_bit_identical() {
        let mut img = RgbImage::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                let v = ((x * 5 + y * 11) % 256) as u8;
                img.put_pixel(x, y, Rgb([v, v / 2, 255 - v]));
            }
        }
        let mask = rect_mask(64, 64, 22, 22, 42, 42);
        let cfg = ColorMatchConfig::default();
        let a = match_color(&img, &mask, &cfg).expect("match");
        let b = match_color(&img, &mask, &cfg).expect("match");
        assert_eq!(a, b, "double run must be bit-identical");
    }
}
