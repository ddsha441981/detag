//! Edge-aware paste-back: the composite that puts an inpainted fill back
//! into the original (P2-049, ADR-0111).
//!
//! The inpainters (LaMa `postprocess`, Telea fallback) hard-composite today:
//! model pixels inside the mask, original pixels outside — a 1 px step at
//! the edge. This pass replaces the hard edge with a feathered blend and,
//! optionally, a Poisson-lite gradient-domain correction.
//!
//! Two modes, both deterministic (FR-D-06), single-threaded, no RNG:
//! - Feather (default): clean the mask (morph open → close, the P2-013
//!   radii), feather it (Gaussian, the P2-014 `prepare_mask` chain), and
//!   alpha-blend the fill over the original (`blend_images` — a convex
//!   combination, so no channel can overshoot). The feather band spans
//!   ±`feather_radius_px` around the edge, so pixels up to that far
//!   OUTSIDE the mask change by up to ~2% — the ADR-0082 contract: the
//!   output equals the original EXACTLY outside the mask ⊕ feather
//!   radius, and the gates' fairness band (P2-013 dilate 2) excludes
//!   the seam neighbourhood from the unmasked comparison.
//! - Poisson-lite (opt-in): the same feathered blend is the Jacobi
//!   initial guess; then a fixed-budget Jacobi Poisson solve runs
//!   inside the (cleaned) mask with guidance = the fill's gradients
//!   and Dirichlet boundary = the original at the mask edge. Pinning
//!   the edge to the original removes the step even when the fill's
//!   tone is off (P2-048's colour match fixes tone first; Poisson
//!   fixes the edge). Poisson mode writes ONLY inside the mask, so
//!   it is bit-exact outside the mask proper. A full mask has no
//!   Dirichlet boundary, so the solve is skipped and the feather
//!   blend (== the fill) is returned.
//!
//! Rules, all pinned by the golden tests below:
//! - Empty mask returns the original unchanged (bit-exact, both modes).
//! - The blend never overshoots (feather mode): every output channel
//!   lies inside [min(orig, fill), max(orig, fill)] per pixel.
//! - Determinism (FR-D-06): fixed march order, fixed arithmetic, no
//!   RNG, single-threaded — a double run is bit-identical.
//! - The Poisson solve is a FIXED iteration budget (no convergence
//!   test, no early exit — the iteration count is the contract, so
//!   two runs agree bit for bit). Small/medium holes converge well
//!   inside the budget; large holes improve partially — the "lite"
//!   in Poisson-lite, stated as a known limit in ADR-0111.
//!
//! No caller yet: the pass is the seam the quality-policy §4 auto-retry
//! flow ("hi-res tiled LaMa + wider feather + color-match pass") and
//! P2-052's backend selection will call. The P2-003–P2-021 parse-only
//! precedent — function + tests, no wiring — keeps this ticket's commit
//! the verified tree.

use image::{GrayImage, Rgb, RgbImage};
use thiserror::Error;

use crate::feather::{blend_images, feather_mask, FeatherError, MAX_FEATHER_RADIUS};
use crate::morphology::{close_mask, open_mask, MorphologyConfig, MorphologyError};
use crate::region::{MAX_REGION_DIMENSION, MAX_REGION_PIXELS};

/// Pixels at or above this mask value count as filled/masked.
const MASK_THRESHOLD: u8 = 128;

/// Default feather radius in pixels (ADR-0082-pinned, `PF_MASK_FEATHER_RADIUS`).
const DEFAULT_FEATHER_RADIUS_PX: u8 = 3;

/// Default Poisson-lite iteration budget (measured knee, see ADR-0111 §5).
const DEFAULT_POISSON_ITERATIONS: u32 = 200;

/// Hard cap on the Poisson-lite iteration budget (fail closed, never hang).
const MAX_POISSON_ITERATIONS: u32 = 2000;

/// Errors from the paste-back pass. Typed, no panics.
#[derive(Debug, Error)]
pub enum CompositeError {
    /// Either image has a zero dimension or exceeds the P2-006 caps.
    #[error("invalid dims ({width}x{height})")]
    InvalidDims { width: u32, height: u32 },
    /// Image and mask dimensions differ.
    #[error("shape mismatch: image {iw}x{ih}, mask {mw}x{mh}")]
    ShapeMismatch { iw: u32, ih: u32, mw: u32, mh: u32 },
    /// A config field is out of its validated range.
    #[error("invalid composite config: {0}")]
    InvalidConfig(&'static str),
    /// The feather/blend leg failed.
    #[error("feather error: {0}")]
    Feather(#[from] FeatherError),
    /// The mask cleanup leg failed.
    #[error("morphology error: {0}")]
    Morphology(#[from] MorphologyError),
}

/// Configuration for [`paste_back`]. All fields validated, fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositeConfig {
    /// Feather radius in pixels around the mask edge (default 3).
    pub feather_radius_px: u8,
    /// Run the Poisson-lite gradient-domain correction (default false).
    pub poisson_lite: bool,
    /// Jacobi iteration budget for the Poisson solve (default 200).
    pub poisson_iterations: u32,
}

impl Default for CompositeConfig {
    fn default() -> Self {
        Self {
            feather_radius_px: DEFAULT_FEATHER_RADIUS_PX,
            poisson_lite: false,
            poisson_iterations: DEFAULT_POISSON_ITERATIONS,
        }
    }
}

impl CompositeConfig {
    /// Validate every field against its cap. A bad value is a config
    /// error, never a silent clamp — clamping would change the blend
    /// without telling the operator.
    pub fn validate(&self) -> Result<(), CompositeError> {
        if self.feather_radius_px > MAX_FEATHER_RADIUS {
            return Err(CompositeError::InvalidConfig(
                "feather_radius_px above MAX_FEATHER_RADIUS",
            ));
        }
        if self.poisson_iterations == 0 || self.poisson_iterations > MAX_POISSON_ITERATIONS {
            return Err(CompositeError::InvalidConfig(
                "poisson_iterations outside 1..=MAX_POISSON_ITERATIONS",
            ));
        }
        Ok(())
    }
}

/// Check dims against the P2-006 caps and return the pixel count.
fn checked_area(width: u32, height: u32) -> Result<u64, CompositeError> {
    if width == 0 || width > MAX_REGION_DIMENSION || height == 0 || height > MAX_REGION_DIMENSION {
        return Err(CompositeError::InvalidDims { width, height });
    }
    let area = u64::from(width) * u64::from(height);
    if area > MAX_REGION_PIXELS {
        return Err(CompositeError::InvalidDims { width, height });
    }
    Ok(area)
}

fn check_shapes(
    original: &RgbImage,
    filled: &RgbImage,
    mask: &GrayImage,
) -> Result<(u32, u32), CompositeError> {
    let (w, h) = original.dimensions();
    checked_area(w, h)?;
    if filled.dimensions() != (w, h) {
        return Err(CompositeError::ShapeMismatch {
            iw: w,
            ih: h,
            mw: filled.width(),
            mh: filled.height(),
        });
    }
    if mask.dimensions() != (w, h) {
        return Err(CompositeError::ShapeMismatch {
            iw: w,
            ih: h,
            mw: mask.width(),
            mh: mask.height(),
        });
    }
    Ok((w, h))
}

/// Mask to bools (pixel >= 128 counts as masked).
fn mask_to_bool(mask: &GrayImage) -> Vec<bool> {
    mask.pixels().map(|p| p[0] >= MASK_THRESHOLD).collect()
}

/// Clean a mask for paste-back: open (remove 1 px specks) then close
/// (fill 1 px pinholes) at the P2-013 default radii. The same chain
/// `prepare_mask` runs before feathering — kept explicit here so the
/// Poisson solve can reuse the cleaned mask as its domain.
fn clean_mask(mask: &[bool], width: u32, height: u32) -> Result<Vec<bool>, CompositeError> {
    let morph = MorphologyConfig::default();
    let opened = open_mask(mask, width, height, morph.open_radius)?;
    let closed = close_mask(&opened, width, height, morph.close_radius)?;
    Ok(closed)
}

/// Largest per-channel step across the mask boundary: for every
/// masked pixel with an unmasked 4-neighbour, the max |Δ| between
/// the two pixels over the three channels. 0 when there is no
/// boundary (empty or full mask). The artifact metric: a hard
/// composite shows the fill's full DC offset here; a good composite
/// shows only the image's natural per-pixel change.
pub fn max_boundary_step(image: &RgbImage, mask: &GrayImage) -> Result<u16, CompositeError> {
    let (w, h) = image.dimensions();
    checked_area(w, h)?;
    if mask.dimensions() != (w, h) {
        return Err(CompositeError::ShapeMismatch {
            iw: w,
            ih: h,
            mw: mask.width(),
            mh: mask.height(),
        });
    }
    let m = mask_to_bool(mask);
    let idx = |x: u32, y: u32| (y * w + x) as usize;
    let mut step: u16 = 0;
    for y in 0..h {
        for x in 0..w {
            if !m[idx(x, y)] {
                continue;
            }
            let p = image.get_pixel(x, y);
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx >= w || ny >= h || m[idx(nx, ny)] {
                    continue;
                }
                let q = image.get_pixel(nx, ny);
                for c in 0..3 {
                    let d = p[c].abs_diff(q[c]) as u16;
                    if d > step {
                        step = d;
                    }
                }
            }
        }
    }
    Ok(step)
}

/// Paste the inpainted `filled` image back into `original` under
/// `mask`: feathered blend by default, plus the Poisson-lite
/// gradient-domain correction when `config.poisson_lite` is set.
/// See the module docs for the exact contract of each mode.
pub fn paste_back(
    original: &RgbImage,
    filled: &RgbImage,
    mask: &GrayImage,
    config: &CompositeConfig,
) -> Result<RgbImage, CompositeError> {
    config.validate()?;
    let (w, h) = check_shapes(original, filled, mask)?;
    let mask_bool = mask_to_bool(mask);
    if !mask_bool.iter().any(|&b| b) {
        return Ok(original.clone());
    }
    let cleaned = clean_mask(&mask_bool, w, h)?;
    let alpha = feather_mask(&cleaned, w, h, config.feather_radius_px)?;
    let mut out = blend_images(original, filled, &alpha)?;
    if config.poisson_lite {
        poisson_correct(
            &mut out,
            original,
            filled,
            &cleaned,
            w,
            h,
            config.poisson_iterations,
        );
    }
    Ok(out)
}

/// Jacobi Poisson-lite correction, in place on `out` (the feathered
/// blend). Solves Δf = Δg inside the mask with f = original on the
/// mask boundary, g = the filled image; `iterations` Jacobi sweeps
/// from the feathered blend as the initial guess. Writes only inside
/// the mask and restores outside-mask pixels to the original, so
/// Poisson mode is bit-exact outside the mask proper. Skipped
/// entirely when the mask has no Dirichlet boundary (full mask).
#[allow(clippy::too_many_arguments)]
fn poisson_correct(
    out: &mut RgbImage,
    original: &RgbImage,
    filled: &RgbImage,
    mask: &[bool],
    w: u32,
    h: u32,
    iterations: u32,
) {
    let idx = |x: u32, y: u32| (y * w + x) as usize;
    // Dirichlet boundary: an unmasked pixel adjacent to the mask.
    let mut is_boundary = vec![false; mask.len()];
    let mut has_boundary = false;
    for y in 0..h {
        for x in 0..w {
            if mask[idx(x, y)] {
                continue;
            }
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx < w && ny < h && mask[idx(nx, ny)] {
                    is_boundary[idx(x, y)] = true;
                    has_boundary = true;
                    break;
                }
            }
        }
    }
    if !has_boundary {
        return;
    }
    // Current values (f32) + guidance divergence per pixel/channel.
    // div_p = Σ_{q∈N(p)} (g_p − g_q); the Jacobi update is
    // f_p = (Σ_{q∈N∩Ω} f_q + Σ_{q∈N∩∂Ω} orig_q + div_p) / |N|.
    let area = mask.len();
    let mut cur = vec![[0.0f32; 3]; area];
    let mut nxt = vec![[0.0f32; 3]; area];
    for (i, px) in out.pixels().enumerate() {
        cur[i] = [f32::from(px[0]), f32::from(px[1]), f32::from(px[2])];
    }
    let neighbours = |x: u32, y: u32| -> [(u32, u32); 4] {
        [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ]
    };
    for _ in 0..iterations {
        for y in 0..h {
            for x in 0..w {
                let i = idx(x, y);
                if !mask[i] {
                    nxt[i] = cur[i];
                    continue;
                }
                let g = filled.get_pixel(x, y);
                let mut sum = [0.0f32; 3];
                let mut n = 0u32;
                for (nx, ny) in neighbours(x, y) {
                    if nx >= w || ny >= h {
                        continue;
                    }
                    n += 1;
                    let j = idx(nx, ny);
                    let gq = filled.get_pixel(nx, ny);
                    for c in 0..3 {
                        sum[c] += f32::from(g[c]) - f32::from(gq[c]);
                    }
                    if mask[j] {
                        for c in 0..3 {
                            sum[c] += cur[j][c];
                        }
                    } else {
                        let oq = original.get_pixel(nx, ny);
                        for c in 0..3 {
                            sum[c] += f32::from(oq[c]);
                        }
                    }
                }
                if n == 0 {
                    nxt[i] = cur[i];
                } else {
                    let nf = n as f32;
                    for c in 0..3 {
                        nxt[i][c] = sum[c] / nf;
                    }
                }
            }
        }
        std::mem::swap(&mut cur, &mut nxt);
    }
    // Write back: solved values inside the mask, original outside.
    for y in 0..h {
        for x in 0..w {
            let i = idx(x, y);
            if mask[i] {
                let v = cur[i];
                out.put_pixel(
                    x,
                    y,
                    Rgb([
                        v[0].round().clamp(0.0, 255.0) as u8,
                        v[1].round().clamp(0.0, 255.0) as u8,
                        v[2].round().clamp(0.0, 255.0) as u8,
                    ]),
                );
            } else {
                out.put_pixel(x, y, *original.get_pixel(x, y));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Luma;

    fn gray_image(w: u32, h: u32, v: u8) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        for px in img.pixels_mut() {
            *px = Rgb([v, v, v]);
        }
        img
    }

    fn gradient_image(w: u32, h: u32) -> RgbImage {
        // Smooth ramp: 100 + x (1 level per pixel), same on all channels.
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = 100u8.saturating_add(x as u8);
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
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

    fn shifted(img: &RgbImage, delta: i16) -> RgbImage {
        let mut out = RgbImage::new(img.width(), img.height());
        for (x, y, px) in img.enumerate_pixels() {
            let mut v = [0u8; 3];
            for c in 0..3 {
                v[c] = (i16::from(px[c]) + delta).clamp(0, 255) as u8;
            }
            out.put_pixel(x, y, Rgb(v));
        }
        out
    }

    fn hard_composite(original: &RgbImage, filled: &RgbImage, mask: &GrayImage) -> RgbImage {
        let mut out = original.clone();
        for (x, y, px) in mask.enumerate_pixels() {
            if px[0] >= MASK_THRESHOLD {
                out.put_pixel(x, y, *filled.get_pixel(x, y));
            }
        }
        out
    }

    #[test]
    fn config_validation() {
        assert!(CompositeConfig::default().validate().is_ok());
        let c = CompositeConfig {
            feather_radius_px: 65,
            ..CompositeConfig::default()
        };
        assert!(c.validate().is_err());
        let c = CompositeConfig {
            feather_radius_px: 64,
            ..CompositeConfig::default()
        };
        assert!(c.validate().is_ok());
        let c = CompositeConfig {
            poisson_iterations: 0,
            ..CompositeConfig::default()
        };
        assert!(c.validate().is_err());
        let c = CompositeConfig {
            poisson_iterations: 2001,
            ..CompositeConfig::default()
        };
        assert!(c.validate().is_err());
        let c = CompositeConfig {
            poisson_iterations: 2000,
            ..CompositeConfig::default()
        };
        assert!(c.validate().is_ok());
    }

    #[test]
    fn empty_mask_returns_original_exact_both_modes() {
        let orig = gradient_image(32, 32);
        let filled = shifted(&orig, 40);
        let mask = GrayImage::new(32, 32);
        for lite in [false, true] {
            let cfg = CompositeConfig {
                poisson_lite: lite,
                ..CompositeConfig::default()
            };
            let out = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
            assert_eq!(out, orig, "empty mask must return the original bit-exact");
        }
    }

    #[test]
    fn full_mask_returns_filled_exact_both_modes() {
        let orig = gradient_image(32, 32);
        let filled = shifted(&orig, 40);
        let mut mask = GrayImage::new(32, 32);
        for px in mask.pixels_mut() {
            *px = Luma([255]);
        }
        for lite in [false, true] {
            let cfg = CompositeConfig {
                poisson_lite: lite,
                ..CompositeConfig::default()
            };
            let out = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
            assert_eq!(out, filled, "full mask must return the fill exactly");
        }
    }

    #[test]
    fn outside_dilated_band_exact_feather_mode() {
        // Patterned image + irregular mask: pixels more than the
        // feather radius from any masked pixel must equal the original.
        let mut orig = RgbImage::new(48, 48);
        for (x, y, px) in orig.enumerate_pixels_mut() {
            let v = ((x * 7 + y * 13) % 256) as u8;
            *px = Rgb([v, 255 - v, (x + y) as u8]);
        }
        let filled = shifted(&orig, -60);
        let mask = rect_mask(48, 48, 20, 20, 28, 28);
        let cfg = CompositeConfig::default();
        let out = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
        // Chebyshev distance from the mask rect; radius 3 => band to 3 px out.
        for y in 0..48 {
            for x in 0..48 {
                let dx = if x < 20 {
                    20 - x
                } else if x >= 28 {
                    x - 27
                } else {
                    0
                };
                let dy = if y < 20 {
                    20 - y
                } else if y >= 28 {
                    y - 27
                } else {
                    0
                };
                let d = dx.max(dy);
                if d > 3 {
                    assert_eq!(
                        out.get_pixel(x, y),
                        orig.get_pixel(x, y),
                        "pixel ({x},{y}) is {d} px from the mask and must be untouched"
                    );
                }
            }
        }
    }

    #[test]
    fn poisson_mode_bit_exact_outside_mask() {
        let orig = gradient_image(32, 32);
        let filled = shifted(&orig, 40);
        let mask = rect_mask(32, 32, 10, 10, 22, 22);
        let cfg = CompositeConfig {
            poisson_lite: true,
            ..CompositeConfig::default()
        };
        let out = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
        for y in 0..32 {
            for x in 0..32 {
                if !(10..22).contains(&x) || !(10..22).contains(&y) {
                    assert_eq!(
                        out.get_pixel(x, y),
                        orig.get_pixel(x, y),
                        "Poisson mode must not touch ({x},{y}) outside the mask"
                    );
                }
            }
        }
    }

    #[test]
    fn determinism_both_modes() {
        let orig = gradient_image(40, 40);
        let filled = shifted(&orig, 25);
        let mask = rect_mask(40, 40, 12, 12, 28, 28);
        for lite in [false, true] {
            let cfg = CompositeConfig {
                poisson_lite: lite,
                ..CompositeConfig::default()
            };
            let a = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
            let b = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
            assert_eq!(a, b, "double run must be bit-identical");
        }
    }

    #[test]
    fn feather_never_overshoots() {
        let orig = gradient_image(32, 32);
        let filled = shifted(&orig, 40);
        let mask = rect_mask(32, 32, 8, 8, 24, 24);
        let out =
            paste_back(&orig, &filled, &mask, &CompositeConfig::default()).expect("paste runs");
        for (x, y, px) in out.enumerate_pixels() {
            for c in 0..3 {
                let o = orig.get_pixel(x, y)[c];
                let f = filled.get_pixel(x, y)[c];
                let (lo, hi) = (o.min(f), o.max(f));
                assert!(
                    px[c] >= lo && px[c] <= hi,
                    "channel {c} at ({x},{y}) = {} outside [{lo},{hi}]",
                    px[c]
                );
            }
        }
    }

    #[test]
    fn shape_errors() {
        let orig = gradient_image(32, 32);
        let filled = shifted(&orig, 10);
        let mask = rect_mask(32, 32, 8, 8, 24, 24);
        let bad = gradient_image(16, 16);
        let cfg = CompositeConfig::default();
        assert!(paste_back(&orig, &bad, &mask, &cfg).is_err());
        let bad_mask = rect_mask(16, 16, 0, 0, 8, 8);
        assert!(paste_back(&orig, &filled, &bad_mask, &cfg).is_err());
        let empty = RgbImage::new(0, 0);
        let empty_mask = GrayImage::new(0, 0);
        assert!(paste_back(&empty, &empty, &empty_mask, &cfg).is_err());
    }

    #[test]
    fn alpha_agrees_with_prepare_mask() {
        // My cleaned+feathered alpha must equal prepare_mask's output:
        // same ops, same order, same radii.
        use crate::feather::prepare_mask;
        let mask = rect_mask(32, 32, 8, 8, 24, 24);
        let bool_mask = mask_to_bool(&mask);
        let cleaned = clean_mask(&bool_mask, 32, 32).expect("clean runs");
        let mine = feather_mask(&cleaned, 32, 32, 3).expect("feather runs");
        let theirs =
            prepare_mask(&bool_mask, 32, 32, &MorphologyConfig::default(), 3).expect("prep runs");
        assert_eq!(mine, theirs, "alpha must match prepare_mask exactly");
    }

    #[test]
    fn poisson_removes_flat_dc_offset_exactly() {
        // Flat image, fill shifted by a constant: the guidance has
        // zero gradient, so the Poisson solution is the constant
        // boundary value — the DC error is removed exactly.
        let orig = gray_image(24, 24, 120);
        let filled = shifted(&orig, 32);
        let mask = rect_mask(24, 24, 8, 8, 16, 16);
        let cfg = CompositeConfig {
            poisson_lite: true,
            ..CompositeConfig::default()
        };
        let out = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
        assert_eq!(out, orig, "Poisson must erase a constant DC offset exactly");
    }

    #[test]
    fn feather_beats_hard_on_gradient_seam() {
        // Gradient + DC-shifted fill: the hard edge shows the full
        // 32-level step; the feathered edge must shrink it a lot.
        let orig = gradient_image(48, 48);
        let filled = shifted(&orig, 32);
        let mask = rect_mask(48, 48, 16, 16, 32, 32);
        let hard = hard_composite(&orig, &filled, &mask);
        let feathered =
            paste_back(&orig, &filled, &mask, &CompositeConfig::default()).expect("paste runs");
        let hard_step = max_boundary_step(&hard, &mask).expect("step runs");
        let feather_step = max_boundary_step(&feathered, &mask).expect("step runs");
        assert_eq!(
            hard_step, 33,
            "hard composite shows offset + 1 natural gradient step"
        );
        assert!(
            feather_step <= 12,
            "feathered step {feather_step} must shrink well below the hard 32"
        );
        assert!(
            feather_step * 3 <= hard_step,
            "feather must improve the seam at least 3x"
        );
    }

    #[test]
    fn poisson_beats_feather_on_gradient_seam() {
        // Same fixture, Poisson-lite must beat the feather (the
        // Dirichlet pin removes the step the feather only softens).
        let orig = gradient_image(48, 48);
        let filled = shifted(&orig, 32);
        let mask = rect_mask(48, 48, 16, 16, 32, 32);
        let feathered =
            paste_back(&orig, &filled, &mask, &CompositeConfig::default()).expect("paste runs");
        let cfg = CompositeConfig {
            poisson_lite: true,
            ..CompositeConfig::default()
        };
        let poisson = paste_back(&orig, &filled, &mask, &cfg).expect("paste runs");
        let feather_step = max_boundary_step(&feathered, &mask).expect("step runs");
        let poisson_step = max_boundary_step(&poisson, &mask).expect("step runs");
        assert!(
            poisson_step < feather_step,
            "Poisson step {poisson_step} must beat feather step {feather_step}"
        );
        assert!(
            poisson_step <= 4,
            "Poisson step {poisson_step} must be near the natural gradient (1/px)"
        );
    }
}
