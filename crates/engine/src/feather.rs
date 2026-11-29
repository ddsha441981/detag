//! Gaussian feather along the mask edge + alpha composite
//! paste-back (P2-014, ADR-0082).
//!
//! The feather turns a binary mask into an alpha map: 1.0 deep
//! inside the mask, 0.0 outside it, and a Gaussian transition band
//! across the edge, so pasting inpainted content back has no hard
//! seam. The blend is the convex combination
//! `out = α·new + (1−α)·orig` per channel — which is the halo
//! guarantee itself: a convex combination can never leave the
//! `[min(orig, new), max(orig, new)]` interval, so no pixel can
//! overshoot and no ringing can appear.
//!
//! The tech-stack doc pins "Mask ops: `imageproc` morphology +
//! custom feather/blend" — the feather and the blend are CUSTOM
//! code; imageproc supplies only the Gaussian blur the feather is
//! built on (`filter::gaussian_blur_f32`, registry sources
//! verified: separable, kernel radius `ceil(2σ)`, normalized, pads
//! by continuity at the border). The blur's σ is `radius / 2`, so
//! the 2%–98% transition band spans ±radius px around the edge.
//!
//! # The radius is config, not a constant
//!
//! The quality policy (`02-REQUIREMENTS/04-quality-policy.md`
//! §7) names the mask feather width as tunable but never numbers
//! it — there is no numeric feather width anywhere in the kit, so
//! this ticket CHOOSES the default and pins it in ADR-0082:
//! radius 3 px. The value lives in [`FeatherConfig`], fed from
//! the `PF_MASK_FEATHER_RADIUS` env var
//! (`crates/core/src/config.rs`), capped at
//! [`MAX_FEATHER_RADIUS`] = 64. Changing the default needs an ADR
//! + the golden suite green, per the policy.
//!
//! # What this does NOT do
//!
//! No caller yet: the real paste-back (P2-049, feather +
//! Poisson-lite guidance) and the mask suite (P2-019, which
//! re-proves the feather invariant as a property) consume these
//! ops — like the P2-003–P2-013 parse-only pieces, this ticket
//! ships the ops + their proof and no fake caller was invented to
//! hide that. No fuzz target: the ops take no untrusted bytes —
//! the mask is validated before any allocation, the radius is a
//! `u8`, the RLE leg they ride on is already fuzzed (P2-012) —
//! and the images are `RgbImage`s built by the caller, not parsed
//! here. Blend works on `RgbImage` only: 16-bit / RGBA sources
//! need conversion at the call site (P2-049 decides).

use crate::morphology::{close_runs, open_runs, MorphologyConfig, MorphologyError};
use crate::region::{MAX_REGION_DIMENSION, MAX_REGION_PIXELS};
use crate::rle::{decode_rle, encode_rle, RleError};
use image::{ImageBuffer, Luma, RgbImage};
use imageproc::filter::gaussian_blur_f32;

/// Largest feather radius any op accepts (ADR-0082 §3).
/// Re-exported from core config — the single source of truth
/// (the boot validator in `detag_core::config` enforces the same
/// bound, so the two can never disagree).
pub use detag_core::config::MAX_FEATHER_RADIUS;

/// Why a feather / blend failed. No panics: every rejection is a
/// value.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum FeatherError {
    /// The dims are outside 1..=8000 per side or exceed 64 MP
    /// (the P2-006 caps, shared with the RLE codec).
    #[error("feather mask dims {0}x{1} are outside 1..=8000 per side or exceed 64 MP")]
    InvalidDims(u32, u32),
    /// The mask slice does not hold exactly `width * height`
    /// pixels.
    #[error("feather mask length {0} does not match dims {1}x{2} ({3} px)")]
    LengthMismatch(usize, u32, u32, u64),
    /// The radius is above [`MAX_FEATHER_RADIUS`].
    #[error("feather radius {0} exceeds the {1} px cap")]
    RadiusTooLarge(u8, u8),
    /// The runs vector violates the RLE wire convention.
    #[error("feather runs are invalid: {0}")]
    InvalidRuns(#[from] RleError),
    /// A morphology leg of [`prepare_mask`] failed (bad cleanup
    /// radii, or an RLE roundtrip that should not happen).
    #[error("feather cleanup failed: {0}")]
    Morphology(#[from] MorphologyError),
    /// The two images given to [`blend_images`] differ in size.
    #[error("blend images differ in size: {0}x{1} vs {2}x{3}")]
    ImageDimsMismatch(u32, u32, u32, u32),
    /// The alpha slice does not hold exactly `width * height`
    /// values.
    #[error("blend alpha length {0} does not match image area {1} px")]
    AlphaLengthMismatch(usize, u64),
    /// The alpha map holds a non-finite value (NaN / infinite) at
    /// the given index — a caller-supplied map, never our own
    /// feather output.
    #[error("blend alpha at index {0} is not finite")]
    NonFiniteAlpha(usize),
}

/// The feather radius, in pixels (ADR-0082 §3).
///
/// Default 3 — the smallest band that hides a 1 px hard edge
/// without smearing detail. Fed from `PF_MASK_FEATHER_RADIUS`
/// (`crates/core/src/config.rs`); validated to
/// `0..=MAX_FEATHER_RADIUS` at boot, so a bad env var fails the
/// service start instead of silently changing the blend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatherConfig {
    /// Feather radius — the Gaussian transition band each side of
    /// the mask edge (default 3).
    pub feather_radius: u8,
}

impl Default for FeatherConfig {
    fn default() -> Self {
        Self { feather_radius: 3 }
    }
}

impl FeatherConfig {
    /// Validate the radius against the cap. A radius above
    /// [`MAX_FEATHER_RADIUS`] is a config error, never a silent
    /// clamp — clamping would change the blend without telling
    /// the operator.
    pub fn validate(&self) -> Result<(), FeatherError> {
        if self.feather_radius > MAX_FEATHER_RADIUS {
            return Err(FeatherError::RadiusTooLarge(
                self.feather_radius,
                MAX_FEATHER_RADIUS,
            ));
        }
        Ok(())
    }

    /// Build the config from the service settings. The caller
    /// (worker / paste-back, P2-049) owns the `Settings`; this is
    /// the only bridge, so engine tests can construct the config
    /// directly without a settings object.
    pub fn from_settings(settings: &detag_core::config::Settings) -> Self {
        Self {
            feather_radius: settings.mask_feather_radius,
        }
    }
}

/// Validate dims against the caps and return the pixel count.
/// The same rule as the RLE codec (`rle::checked_area`, kept
/// private there), so the two can never disagree about what "in
/// bounds" means.
fn checked_area(width: u32, height: u32) -> Result<u64, FeatherError> {
    if width == 0 || width > MAX_REGION_DIMENSION || height == 0 || height > MAX_REGION_DIMENSION {
        return Err(FeatherError::InvalidDims(width, height));
    }
    let area = u64::from(width) * u64::from(height);
    if area > MAX_REGION_PIXELS {
        return Err(FeatherError::InvalidDims(width, height));
    }
    Ok(area)
}

fn check_mask(mask: &[bool], width: u32, height: u32) -> Result<u64, FeatherError> {
    let area = checked_area(width, height)?;
    if mask.len() as u64 != area {
        return Err(FeatherError::LengthMismatch(
            mask.len(),
            width,
            height,
            area,
        ));
    }
    Ok(area)
}

fn check_radius(radius: u8) -> Result<(), FeatherError> {
    if radius > MAX_FEATHER_RADIUS {
        return Err(FeatherError::RadiusTooLarge(radius, MAX_FEATHER_RADIUS));
    }
    Ok(())
}

/// Feather a binary mask into an alpha map: 1.0 deep inside the
/// mask, 0.0 outside it, Gaussian transition across the edge
/// (σ = `radius / 2`, so the 2%–98% band spans ±radius px).
///
/// Radius 0 returns the hard alpha (exact 0.0 / 1.0, no blur
/// call — `gaussian_blur_f32` panics on σ ≤ 0). Uniform masks
/// stay uniform: the blur of a constant is the constant, and the
/// blur pads by continuity at the border, so a mask touching the
/// image edge keeps α = 1 at the edge.
pub fn feather_mask(
    mask: &[bool],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<f32>, FeatherError> {
    check_mask(mask, width, height)?;
    check_radius(radius)?;
    if radius == 0 {
        return Ok(mask.iter().map(|&p| if p { 1.0 } else { 0.0 }).collect());
    }
    let sigma = f32::from(radius) / 2.0;
    let gray = ImageBuffer::<Luma<f32>, Vec<f32>>::from_fn(width, height, |x, y| {
        let i = (y * width + x) as usize;
        Luma([if mask[i] { 1.0 } else { 0.0 }])
    });
    let blurred = gaussian_blur_f32(&gray, sigma);
    Ok(blurred
        .into_raw()
        .into_iter()
        .map(|a| a.clamp(0.0, 1.0))
        .collect())
}

/// Feather RLE runs directly: decode → feather (P2-012), so
/// callers holding the wire form never hand-roll the roundtrip.
/// Agrees exactly with [`feather_mask`] on the decoded mask.
pub fn feather_mask_runs(
    runs: &[u32],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<f32>, FeatherError> {
    let mask = decode_rle(runs, width, height)?;
    feather_mask(&mask, width, height, radius)
}

/// Alpha-composite `replacement` over `original` under `alpha`:
/// `out = α·new + (1−α)·orig` per channel, rounded to u8.
///
/// A convex combination, so every output channel lies inside
/// `[min(orig, new), max(orig, new)]` — no overshoot, no ringing,
/// by construction. Alpha values are clamped to [0, 1]; a
/// non-finite alpha is rejected (fail-closed on a
/// caller-supplied map — our own feather output is finite by
/// construction).
pub fn blend_images(
    original: &RgbImage,
    replacement: &RgbImage,
    alpha: &[f32],
) -> Result<RgbImage, FeatherError> {
    let (width, height) = original.dimensions();
    let (rw, rh) = replacement.dimensions();
    if (rw, rh) != (width, height) {
        return Err(FeatherError::ImageDimsMismatch(width, height, rw, rh));
    }
    let area = u64::from(width) * u64::from(height);
    if alpha.len() as u64 != area {
        return Err(FeatherError::AlphaLengthMismatch(alpha.len(), area));
    }
    let mut out = RgbImage::new(width, height);
    for (i, (o, n)) in original.pixels().zip(replacement.pixels()).enumerate() {
        let a = alpha[i];
        if !a.is_finite() {
            return Err(FeatherError::NonFiniteAlpha(i));
        }
        let a = a.clamp(0.0, 1.0);
        let mut px = [0u8; 3];
        for c in 0..3 {
            let v = a * f32::from(n[c]) + (1.0 - a) * f32::from(o[c]);
            px[c] = v.round().clamp(0.0, 255.0) as u8;
        }
        out.put_pixel((i as u32) % width, (i as u32) / width, image::Rgb(px));
    }
    Ok(out)
}

/// Clean a mask for paste-back, then feather it: open (remove 1 px
/// specks) then close (fill 1 px pinholes) at the configured
/// [`MorphologyConfig`] radii, then [`feather_mask`] at
/// `feather_radius`.
///
/// This is the ADR-0081 consequence made real — the feather
/// pipeline consumes the P2-013 cleanup ops before feathering, so
/// a speck never becomes a feathered island and a pinhole never
/// becomes a feathered hole. The caller (P2-049) owns the wiring;
/// this fn only fixes the order (open then close: denoise first,
/// then fill).
pub fn prepare_mask(
    mask: &[bool],
    width: u32,
    height: u32,
    morph: &MorphologyConfig,
    feather_radius: u8,
) -> Result<Vec<f32>, FeatherError> {
    morph.validate()?;
    check_radius(feather_radius)?;
    let runs = encode_rle(mask, width, height)?;
    let opened = open_runs(&runs, width, height, morph.open_radius)?;
    let closed = close_runs(&opened, width, height, morph.close_radius)?;
    feather_mask_runs(&closed, width, height, feather_radius)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rle::encode_rle;

    /// Row-major index into a `width`-wide image.
    fn idx(x: u32, y: u32, width: u32) -> usize {
        (y * width + x) as usize
    }

    /// A `width`x`height` mask with a solid `bw`x`bh` block at
    /// (`bx`, `by`), everything else background.
    fn block_mask(width: u32, height: u32, bx: u32, by: u32, bw: u32, bh: u32) -> Vec<bool> {
        let mut mask = vec![false; (width * height) as usize];
        for y in by..by + bh {
            for x in bx..bx + bw {
                mask[idx(x, y, width)] = true;
            }
        }
        mask
    }

    /// A solid-colour `RgbImage`.
    fn solid(width: u32, height: u32, v: [u8; 3]) -> RgbImage {
        RgbImage::from_fn(width, height, |_, _| image::Rgb(v))
    }

    #[test]
    fn radius_zero_is_the_hard_edge() {
        let mask = block_mask(5, 5, 1, 1, 3, 3);
        let alpha = feather_mask(&mask, 5, 5, 0).unwrap();
        for (i, &m) in mask.iter().enumerate() {
            assert_eq!(alpha[i], if m { 1.0 } else { 0.0 });
        }
    }

    #[test]
    fn empty_and_full_masks_stay_uniform() {
        // The blur of a constant is the constant — at every
        // radius, including at the border (continuity padding).
        // Full is 1.0 up to float error (the kernel weights sum
        // to 1 ± a few ULPs); empty is exactly 0.0.
        for radius in [1, 3, 64] {
            let empty = vec![false; 6 * 6];
            assert!(feather_mask(&empty, 6, 6, radius)
                .unwrap()
                .iter()
                .all(|&a| a == 0.0));
            let full = vec![true; 6 * 6];
            assert!(feather_mask(&full, 6, 6, radius)
                .unwrap()
                .iter()
                .all(|&a| (a - 1.0).abs() < 1e-6));
        }
    }

    #[test]
    fn straight_edge_transition_is_monotone_and_banded() {
        // Left half foreground, right half background; edge
        // between x=4 and x=5. Radius 4 (σ=2): α(x) ≈ Φ((4.5−x)/2).
        let mut mask = vec![false; 10 * 10];
        for y in 0..10 {
            for x in 0..5 {
                mask[idx(x, y, 10)] = true;
            }
        }
        let alpha = feather_mask(&mask, 10, 10, 4).unwrap();
        let row = |x: u32| alpha[idx(x, 5, 10)];
        assert!(row(0) > 0.95, "deep inside: {}", row(0));
        assert!((0.5..0.7).contains(&row(4)), "edge inside: {}", row(4));
        assert!((0.3..0.5).contains(&row(5)), "edge outside: {}", row(5));
        assert!(row(9) < 0.05, "far outside: {}", row(9));
        for x in 0..9 {
            assert!(row(x) >= row(x + 1), "α must not rise past the edge");
        }
    }

    #[test]
    fn transition_width_matches_radius() {
        // 21x7, columns 0..11 foreground; radius 4: at distance
        // ≥ 4 px inside α ≥ 0.9, at distance ≥ 4 px outside α ≤ 0.1
        // (the 2%–98% band is ±radius).
        let mut mask = vec![false; 21 * 7];
        for y in 0..7 {
            for x in 0..11 {
                mask[idx(x, y, 21)] = true;
            }
        }
        let alpha = feather_mask(&mask, 21, 7, 4).unwrap();
        assert!(alpha[idx(7, 3, 21)] >= 0.9, "4px inside");
        assert!(alpha[idx(14, 3, 21)] <= 0.1, "4px outside");
    }

    #[test]
    fn border_mask_keeps_alpha_one_at_the_edge() {
        // Foreground columns 0..4, radius 3: continuity padding
        // means the border column blurs against foreground, not
        // against zeros — every tap from x=0 lands on foreground.
        let mask = block_mask(8, 6, 0, 0, 4, 6);
        let alpha = feather_mask(&mask, 8, 6, 3).unwrap();
        assert!(alpha[idx(0, 2, 8)] >= 0.9, "border column");
        // 4 px from the nearest foreground: beyond the kernel
        // support (ceil(radius) = 3), so exactly 0.
        assert_eq!(alpha[idx(7, 2, 8)], 0.0);
    }

    #[test]
    fn blur_support_is_exact() {
        // One foreground pixel, radius 2 (kernel radius 2): a
        // pixel at Chebyshev distance 3 is exactly 0, the centre
        // is strictly inside (0, 1).
        let mut mask = vec![false; 9 * 9];
        mask[idx(4, 4, 9)] = true;
        let alpha = feather_mask(&mask, 9, 9, 2).unwrap();
        assert_eq!(alpha[idx(1, 4, 9)], 0.0);
        assert_eq!(alpha[idx(4, 1, 9)], 0.0);
        assert_eq!(alpha[idx(1, 1, 9)], 0.0);
        let centre = alpha[idx(4, 4, 9)];
        assert!(centre > 0.0 && centre < 1.0, "centre: {centre}");
        assert!(centre > alpha[idx(5, 4, 9)], "centre beats neighbour");
    }

    #[test]
    fn runs_form_matches_mask_form() {
        let mask = block_mask(8, 8, 2, 2, 4, 3);
        let runs = encode_rle(&mask, 8, 8).unwrap();
        let a = feather_mask(&mask, 8, 8, 3).unwrap();
        let b = feather_mask_runs(&runs, 8, 8, 3).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn blend_empty_is_original_and_full_is_replacement() {
        let orig = solid(4, 4, [10, 20, 30]);
        let new = solid(4, 4, [200, 210, 220]);
        let empty = feather_mask(&[false; 16], 4, 4, 3).unwrap();
        assert_eq!(blend_images(&orig, &new, &empty).unwrap(), orig);
        let full = feather_mask(&[true; 16], 4, 4, 3).unwrap();
        assert_eq!(blend_images(&orig, &new, &full).unwrap(), new);
    }

    #[test]
    fn blend_hard_edge_is_exact() {
        // Radius 0: outside the mask the output IS the original,
        // inside it IS the replacement — pixel-exact, the
        // feather invariant in its sharpest form.
        let orig = solid(4, 4, [0, 0, 0]);
        let new = solid(4, 4, [255, 255, 255]);
        let mask = block_mask(4, 4, 1, 1, 2, 2);
        let alpha = feather_mask(&mask, 4, 4, 0).unwrap();
        let out = blend_images(&orig, &new, &alpha).unwrap();
        for y in 0..4 {
            for x in 0..4 {
                let want = if (1..3).contains(&x) && (1..3).contains(&y) {
                    [255, 255, 255]
                } else {
                    [0, 0, 0]
                };
                assert_eq!(out.get_pixel(x, y).0, want, "at {x},{y}");
            }
        }
    }

    /// Golden halo case 1 — solid black background, white disk
    /// replacement: along a ray approaching the edge the output
    /// is monotone (no ringing); the far corner is exactly the
    /// original (beyond the kernel support) and the block centre
    /// is exactly the replacement (deep inside, α ≈ 1 rounds to
    /// 255). The block is 8x8 in a 15x15 image so the centre is
    /// > radius px from any background.
    #[test]
    fn halo_solid_background_ray_is_monotone() {
        let orig = solid(15, 15, [0, 0, 0]);
        let new = solid(15, 15, [255, 255, 255]);
        let mask = block_mask(15, 15, 4, 4, 8, 8);
        let alpha = feather_mask(&mask, 15, 15, 3).unwrap();
        let out = blend_images(&orig, &new, &alpha).unwrap();
        let mut prev = 0u8;
        for x in 0..=7 {
            let v = out.get_pixel(x, 7).0[0];
            assert!(v >= prev, "ringing at x={x}: {prev} -> {v}");
            prev = v;
        }
        assert_eq!(out.get_pixel(0, 7).0[0], 0);
        assert_eq!(out.get_pixel(7, 7).0[0], 255);
    }

    /// Golden halo case 2 — linear-gradient background, contrasting
    /// patch: the blend is a convex combination, so every output
    /// channel stays inside [min(orig, new), max(orig, new)] at
    /// every pixel — no overshoot anywhere in the band.
    #[test]
    fn halo_gradient_background_never_overshoots() {
        let mut orig = RgbImage::new(12, 12);
        for y in 0..12 {
            for x in 0..12 {
                let g = (x * 20) as u8;
                orig.put_pixel(x, y, image::Rgb([g, g / 2, 40]));
            }
        }
        let new = solid(12, 12, [200, 30, 90]);
        let mask = block_mask(12, 12, 4, 4, 4, 4);
        let alpha = feather_mask(&mask, 12, 12, 3).unwrap();
        let out = blend_images(&orig, &new, &alpha).unwrap();
        for y in 0..12 {
            for x in 0..12 {
                let o = orig.get_pixel(x, y).0;
                let n = new.get_pixel(x, y).0;
                let v = out.get_pixel(x, y).0;
                for c in 0..3 {
                    let (lo, hi) = (o[c].min(n[c]), o[c].max(n[c]));
                    assert!(
                        (lo..=hi).contains(&v[c]),
                        "overshoot at {x},{y} ch{c}: {} outside [{lo},{hi}]",
                        v[c]
                    );
                }
            }
        }
    }

    /// Golden halo case 3 — checkerboard texture: the sharpest
    /// background the blend will ever see; still no overshoot, and
    /// pixels ≥ 4 px from the mask (beyond the radius-3 kernel
    /// support) are the original exactly.
    #[test]
    fn halo_checkerboard_texture() {
        let mut orig = RgbImage::new(16, 16);
        for y in 0..16 {
            for x in 0..16 {
                let v = if (x + y) % 2 == 0 { 0u8 } else { 255u8 };
                orig.put_pixel(x, y, image::Rgb([v, v, v]));
            }
        }
        let new = solid(16, 16, [128, 128, 128]);
        let mask = block_mask(16, 16, 6, 6, 4, 4);
        let alpha = feather_mask(&mask, 16, 16, 3).unwrap();
        let out = blend_images(&orig, &new, &alpha).unwrap();
        for y in 0..16 {
            for x in 0..16 {
                let o = orig.get_pixel(x, y).0[0];
                let v = out.get_pixel(x, y).0[0];
                let (lo, hi) = (o.min(128), o.max(128));
                assert!((lo..=hi).contains(&v), "overshoot at {x},{y}: {v}");
                if x <= 2 || x >= 13 || y <= 2 || y >= 13 {
                    assert_eq!(v, o, "outside-mask untouched at {x},{y}");
                }
            }
        }
    }

    /// Golden halo case 4 — mask touching the image border: the
    /// border edge feathers inward only; the border column itself
    /// is fully replaced (its whole kernel footprint is
    /// foreground), the far corner fully original.
    #[test]
    fn halo_border_mask() {
        let orig = solid(8, 8, [0, 0, 0]);
        let new = solid(8, 8, [255, 255, 255]);
        let mask = block_mask(8, 8, 0, 0, 4, 8);
        let alpha = feather_mask(&mask, 8, 8, 3).unwrap();
        let out = blend_images(&orig, &new, &alpha).unwrap();
        assert_eq!(out.get_pixel(0, 4).0[0], 255, "border column replaced");
        assert_eq!(out.get_pixel(7, 4).0[0], 0, "far corner original");
        let mid = out.get_pixel(3, 4).0[0];
        assert!(mid > 0 && mid < 255, "transition pixel: {mid}");
    }

    #[test]
    fn blend_rejects_bad_inputs() {
        let orig = solid(4, 4, [0, 0, 0]);
        let new = solid(4, 4, [255, 255, 255]);
        let alpha = vec![0.5f32; 16];
        assert!(matches!(
            blend_images(&orig, &solid(3, 4, [0, 0, 0]), &alpha),
            Err(FeatherError::ImageDimsMismatch(4, 4, 3, 4))
        ));
        assert!(matches!(
            blend_images(&orig, &new, &alpha[..15]),
            Err(FeatherError::AlphaLengthMismatch(15, 16))
        ));
        let mut nan = vec![0.5f32; 16];
        nan[7] = f32::NAN;
        assert_eq!(
            blend_images(&orig, &new, &nan),
            Err(FeatherError::NonFiniteAlpha(7))
        );
        // Out-of-range alpha is clamped, not rejected.
        let mut over = vec![0.5f32; 16];
        over[0] = 2.0;
        over[1] = -1.0;
        let out = blend_images(&orig, &new, &over).unwrap();
        assert_eq!(out.get_pixel(0, 0).0, [255, 255, 255]);
        assert_eq!(out.get_pixel(1, 0).0, [0, 0, 0]);
    }

    #[test]
    fn feather_rejects_bad_inputs() {
        assert_eq!(
            feather_mask(&[true; 4], 2, 2, 65),
            Err(FeatherError::RadiusTooLarge(65, MAX_FEATHER_RADIUS))
        );
        // Radius 64 is admitted (cap is inclusive).
        assert!(feather_mask(&[true; 4], 2, 2, 64).is_ok());
        assert_eq!(
            feather_mask(&[true; 3], 2, 2, 1),
            Err(FeatherError::LengthMismatch(3, 2, 2, 4))
        );
        assert!(matches!(
            feather_mask(&[true; 4], 0, 2, 1),
            Err(FeatherError::InvalidDims(0, 2))
        ));
        assert!(matches!(
            feather_mask_runs(&[1, 1], 3, 2, 1),
            Err(FeatherError::InvalidRuns(_))
        ));
    }

    #[test]
    fn prepare_mask_cleans_before_feathering() {
        // 15x15: solid block rows/cols 4..11, a 1 px speck at
        // (0,0), a 1 px pinhole at the block centre (7,7).
        // Open removes the speck, close fills the hole — so the
        // speck's alpha is exactly 0 (it is 4 px from the block,
        // beyond the radius-3 kernel) and the centre is ~1 (its
        // whole kernel footprint is foreground after cleanup).
        let mut mask = block_mask(15, 15, 4, 4, 8, 8);
        mask[idx(0, 0, 15)] = true;
        mask[idx(7, 7, 15)] = false;
        let morph = MorphologyConfig::default();
        let alpha = prepare_mask(&mask, 15, 15, &morph, 3).unwrap();
        assert_eq!(alpha[idx(0, 0, 15)], 0.0, "speck removed");
        assert!(alpha[idx(7, 7, 15)] > 0.99, "pinhole filled");
        // Without the cleanup the speck would feather in.
        let raw = feather_mask(&mask, 15, 15, 3).unwrap();
        assert!(raw[idx(0, 0, 15)] > 0.0, "raw feather keeps the speck");
        // Radius 0 in prepare_mask still cleans (hard edge).
        let hard = prepare_mask(&mask, 15, 15, &morph, 0).unwrap();
        assert_eq!(hard[idx(0, 0, 15)], 0.0);
        assert_eq!(hard[idx(7, 7, 15)], 1.0);
    }

    #[test]
    fn config_defaults_and_validation() {
        let cfg = FeatherConfig::default();
        assert_eq!(cfg.feather_radius, 3);
        assert!(cfg.validate().is_ok());
        let mut bad = cfg;
        bad.feather_radius = 65;
        assert_eq!(
            bad.validate(),
            Err(FeatherError::RadiusTooLarge(65, MAX_FEATHER_RADIUS))
        );
        // The Settings bridge carries the service default.
        let settings = detag_core::config::Settings::default();
        assert_eq!(FeatherConfig::from_settings(&settings), cfg);
    }

    /// Deterministic xorshift64 — the property test needs a PRNG
    /// and the engine has no `rand` dep, so it owns a seeded one
    /// (the P2-012/P2-013 precedent: the 1000 cases are identical
    /// on every run).
    struct XorShift64(u64);

    impl XorShift64 {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    #[test]
    fn property_alpha_bounds_and_support_1000_cases() {
        // Seeded xorshift, dims 1..=32, radius 0..=3: on every
        // random mask, α stays in [0, 1]; α is exactly 0 where
        // the radius-neighbourhood is all background and exactly
        // 1 where it is all foreground; and blending random
        // images under that α never overshoots. This is the
        // feather invariant + the halo guarantee at property
        // scale, not just on fixtures.
        let mut rng = XorShift64(0x9E3779B97F4A7C15);
        for _case in 0..1000 {
            let width = (rng.next() % 32 + 1) as u32;
            let height = (rng.next() % 32 + 1) as u32;
            let radius = (rng.next() % 4) as u8;
            let area = (width * height) as usize;
            let mask: Vec<bool> = (0..area).map(|_| rng.next().is_multiple_of(2)).collect();
            let alpha = feather_mask(&mask, width, height, radius).unwrap();
            assert_eq!(alpha.len(), area);
            // Random images for the blend leg.
            let mut orig = RgbImage::new(width, height);
            let mut new = RgbImage::new(width, height);
            for y in 0..height {
                for x in 0..width {
                    let o = [
                        (rng.next() % 256) as u8,
                        (rng.next() % 256) as u8,
                        (rng.next() % 256) as u8,
                    ];
                    let n = [
                        (rng.next() % 256) as u8,
                        (rng.next() % 256) as u8,
                        (rng.next() % 256) as u8,
                    ];
                    orig.put_pixel(x, y, image::Rgb(o));
                    new.put_pixel(x, y, image::Rgb(n));
                }
            }
            let out = blend_images(&orig, &new, &alpha).unwrap();
            let support = radius as i32;
            for y in 0..height as i32 {
                for x in 0..width as i32 {
                    let a = alpha[(y as u32 * width + x as u32) as usize];
                    assert!((0.0..=1.0).contains(&a), "α out of range: {a}");
                    // Neighbourhood inside the blur support?
                    let mut any_fg = false;
                    let mut all_fg = true;
                    for dy in -support..=support {
                        for dx in -support..=support {
                            let (nx, ny) = (x + dx, y + dy);
                            if nx < 0 || ny < 0 || nx >= width as i32 || ny >= height as i32 {
                                continue;
                            }
                            let m = mask[(ny as u32 * width + nx as u32) as usize];
                            any_fg |= m;
                            all_fg &= m;
                        }
                    }
                    if !any_fg {
                        assert_eq!(a, 0.0, "α must be 0 far from foreground");
                    }
                    if all_fg {
                        // 1.0 up to float error: the kernel weights
                        // sum to 1 ± a few ULPs.
                        assert!(a > 1.0 - 1e-6, "α must be ~1 deep inside foreground");
                    }
                    let o = orig.get_pixel(x as u32, y as u32).0;
                    let n = new.get_pixel(x as u32, y as u32).0;
                    let v = out.get_pixel(x as u32, y as u32).0;
                    for c in 0..3 {
                        let (lo, hi) = (o[c].min(n[c]), o[c].max(n[c]));
                        assert!((lo..=hi).contains(&v[c]), "overshoot in property case");
                    }
                }
            }
        }
    }
}
