//! Hi-res mode for large masks (P2-050, ADR-0112, FR-D-02, FR-D-05, FR-D-06):
//! when the mask area exceeds a threshold, the fill runs tiled at
//! (near-)native resolution instead of the single-pass 512
//! downscale, and the quality-policy §4 auto-retry always routes
//! through this stronger plan.
//!
//! # Why hi-res exists (ADR-0107 vs ADR-0108)
//!
//! The LaMa runner (P2-045) scales the max side to 512 and
//! black-pads to 512x512 — a 1024x1024 image is filled at half
//! resolution, a 4K image at one-eighth. The tile engine (P2-046)
//! runs each tile through the same model at the tile's own
//! resolution, so a 512 px tile is filled natively. Hi-res mode
//! is the decision to take the tiled path, plus the retry recipe
//! that uses it.
//!
//! # The threshold (ADR-0112 §2, probe-measured)
//!
//! `HiResConfig::mask_area_threshold_px` (default 16,384 px =
//! 128x128) is chosen from the probe, not from the spec — the
//! kit names no number (the P2-014/P2-015 precedent). Measured
//! on a 1024x1024 gradient with the real big-lama model
//! (temporary probe, deleted before the commit):
//!
//! | mask | area | single-pass | tiled (512) | delta |
//! | --- | --- | --- | --- | --- |
//! | strip 600x20 | 12,000 | 23.09 dB | 43.07 dB | +19.97 |
//! | strip 600x40 | 24,000 | 24.83 dB | 43.72 dB | +18.89 |
//! | strip 600x80 | 48,000 | 24.15 dB | 42.85 dB | +18.71 |
//! | strip 600x160 | 96,000 | 22.17 dB | 46.39 dB | +24.22 |
//! | strip 600x320 | 192,000 | 21.35 dB | 40.14 dB | +18.79 |
//! | square 64x64 | 4,096 | 13.77 dB | 14.64 dB | +0.87 |
//! | square 128x128 | 16,384 | 18.98 dB | 15.57 dB | −3.41 |
//!
//! The win is geometry-dependent, not area-dependent: elongated
//! holes win +19..24 dB from tiling at every measured area, while
//! compact holes gain nothing (the 128 square is 3.4 dB WORSE
//! tiled — a compact hole's nearest context is far in every
//! direction, so the global view of the single pass beats the
//! local view of a tile). 16,384 is the only threshold with zero
//! measured misfires: every hole above it wins big, and the one
//! hole below it that would win (the 12,000 px strip) is
//! recovered by the retry, which always uses hi-res. The
//! threshold is a heuristic — the ADR states the shape
//! dependence plainly rather than pretending area predicts the
//! win.
//!
//! # The multi-scale blend (ADR-0112 §3, probe-measured)
//!
//! [`blend_multiscale`] takes the low frequency from `low` and
//! the high frequency from `high` inside the mask (`low` outside
//! it): `out = blur(low) + (high - blur(high))`. The mechanism
//! is proven by the unit tests (a flat DC offset in `high` is
//! pulled back to `low`'s tone; checker detail in `high`
//! survives). But the obvious wiring — low = single-pass fill,
//! high = tiled fill — is MEASURED to degrade on every fixture
//! this VM can run: blended 25–36 dB against tiled 43.72 dB on
//! the 600x40 strip at every sigma 4–64, because the
//! single-pass fill's low frequency carries the same dark-drag
//! artifact (the model fills the hole interior ~25 levels too
//! dark — ADR-0108 §6) that the tiled fill does not. The
//! two-scale-tiled variant (low = one 1024 tile at 25.84 dB,
//! high = 512 tiles at 43.72 dB) degrades the same way (blended
//! 27–33 dB). So the blend ships as a proven library function
//! and is NOT wired into [`run_hires`]: wiring it would ship
//! worse quality, which the quality doctrine forbids. Admission
//! yardstick for any future wiring (P2-052): blended masked
//! PSNR `>=` tiled masked PSNR − 1 dB on the strip fixture.
//!
//! # The retry (quality policy §4)
//!
//! The gate flow retries a failed gate ONCE with a stronger
//! plan: hi-res tiled LaMa + wider feather + color-match pass.
//! [`retry_plan`] is that decision: `None` when already
//! retried (the policy retries once — a second retry would loop
//! on a failing gate), otherwise `Some(RetryPlan)` with
//! `use_hires: true` (the retry ALWAYS uses hi-res, whatever
//! the mask area — the ticket AC), the wider feather
//! (`retry_feather_radius_px`, default 8 — the P2-049 probe:
//! seam step 10 at r=3 → 4 at r=8) and color-match on. The
//! plan is data, not execution: the P2-052 facade owns wiring
//! it into the pipeline; this module's [`run_hires`] executes a
//! plan-shaped run (tiled fill → [`match_color`] →
//! [`paste_back`]) with caller-supplied composite / color-match
//! configs.
//!
//! # Pipeline order
//!
//! fill (tiled) → match_color (P2-048) → composite (P2-049),
//! the ADR-0111 order. `run_hires` does not apply the
//! multi-scale blend (see §3). No production caller yet (the
//! P2-052 facade owns wiring; the P2-003–P2-021 parse-only
//! precedent). No new PF_ var (struct-level config only, the
//! P2-048 precedent). No registry/config/openapi/eval changes;
//! `just eval` baseline unchanged.
//!
//! Deterministic (FR-D-06): fixed plan order, fixed blur,
//! fixed iteration-free blend — double-run bit-identical (unit
//! test).

use image::{imageops, GrayImage, Rgb, RgbImage};
use thiserror::Error;

use crate::colormatch::{match_color, ColorMatchConfig, ColorMatchError};
use crate::composite::{paste_back, CompositeConfig, CompositeError};
use crate::feather::MAX_FEATHER_RADIUS;
use crate::inpaint::InpaintError;
use crate::region::{BoundingBox, MAX_REGION_DIMENSION, MAX_REGION_PIXELS};
use crate::tile_engine::{execute_tile_plan, TileEngineConfig, TileEngineError};
use crate::tiles::{plan_tiles, TileConfig, TileError};

/// Default hi-res trigger (ADR-0112 §2): a mask larger than
/// 128x128 px takes the tiled path. The probe's only
/// zero-misfire threshold — see the module docs.
pub const DEFAULT_MASK_AREA_THRESHOLD_PX: u64 = 16_384;

/// Default fine tile edge in px (ADR-0112 §2): 512 runs the
/// model natively (its fixed 512 I/O, ADR-0107); a 1024 tile
/// would be downscaled 2x inside the model. The planner's
/// default tile edge is 1024 (ADR-0084) — hi-res deliberately
/// uses the smaller tile.
pub const DEFAULT_HIRES_TILE_SIZE: u32 = 512;

/// Default multi-scale blend blur in px (ADR-0112 §3): the
/// Gaussian sigma separating low from high frequency. The
/// probe swept 4–64; 16 is the middle of the sweep and the
/// value the DC-shift check used. The blend is not wired into
/// [`run_hires`] (see §3), so this is the library default for
/// a future caller, not a live knob.
pub const DEFAULT_MULTISCALE_BLUR_SIGMA_PX: f32 = 16.0;

/// Default retry feather radius in px (ADR-0112 §4, quality
/// policy §4 "wider feather"): 8, against the composite
/// default 3. The P2-049 probe measured seam step 10 at r=3 →
/// 4 at r=8 on the offset fixture.
pub const DEFAULT_RETRY_FEATHER_RADIUS_PX: u8 = 8;

/// Mask threshold: a pixel `>= 128` counts as masked (the
/// P2-045/048/049 precedent).
const MASK_THRESHOLD: u8 = 128;

/// Failures of hi-res mode.
#[derive(Debug, Error)]
pub enum HiResError {
    /// The hi-res config breaks a structural invariant.
    #[error("invalid hi-res config: {0}")]
    InvalidConfig(String),
    /// The input image has a zero dimension.
    #[error("cannot run hi-res on an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The mask dimensions differ from the image dimensions.
    #[error("mask {0}x{1} does not match image {2}x{3}")]
    ShapeMismatch(u32, u32, u32, u32),
    /// The tile plan itself is invalid (dims / tile outside
    /// the image).
    #[error("tile plan error: {0}")]
    Tile(#[from] TileError),
    /// The tiled fill failed.
    #[error("tile engine error: {0}")]
    TileEngine(#[from] TileEngineError),
    /// A tile run failed.
    #[error("tile inpaint error: {0}")]
    Inpaint(#[from] InpaintError),
    /// The color-match pass failed.
    #[error("color-match error: {0}")]
    ColorMatch(#[from] ColorMatchError),
    /// The paste-back failed.
    #[error("composite error: {0}")]
    Composite(#[from] CompositeError),
}

/// Configuration for hi-res mode (P2-050, ADR-0112). All fields
/// validated, fail closed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HiResConfig {
    /// Mask area in pixels above which the first pass takes the
    /// tiled path (default 16,384 — ADR-0112 §2).
    pub mask_area_threshold_px: u64,
    /// Tile config for the hi-res pass (default tile 512 /
    /// overlap 64 / margin 32 — the fine scale, ADR-0112 §2).
    pub tile: TileConfig,
    /// Gaussian sigma in px for [`blend_multiscale`] (default
    /// 16.0 — ADR-0112 §3).
    pub multiscale_blur_sigma_px: f32,
    /// Feather radius the retry's paste-back uses (default 8 —
    /// ADR-0112 §4, quality policy §4 "wider feather").
    pub retry_feather_radius_px: u8,
}

impl Default for HiResConfig {
    fn default() -> Self {
        Self {
            mask_area_threshold_px: DEFAULT_MASK_AREA_THRESHOLD_PX,
            tile: TileConfig {
                tile_size: DEFAULT_HIRES_TILE_SIZE,
                overlap: TileConfig::default().overlap,
                blend_margin: TileConfig::default().blend_margin,
            },
            multiscale_blur_sigma_px: DEFAULT_MULTISCALE_BLUR_SIGMA_PX,
            retry_feather_radius_px: DEFAULT_RETRY_FEATHER_RADIUS_PX,
        }
    }
}

impl HiResConfig {
    /// Validate every field. A bad value is a config error,
    /// never a silent clamp — clamping would change the routing
    /// without telling the operator (the `tiles.rs` precedent).
    pub fn validate(&self) -> Result<(), HiResError> {
        if self.mask_area_threshold_px == 0 {
            return Err(HiResError::InvalidConfig(
                "mask_area_threshold_px must be >= 1".to_string(),
            ));
        }
        if !self.multiscale_blur_sigma_px.is_finite() || self.multiscale_blur_sigma_px <= 0.0 {
            return Err(HiResError::InvalidConfig(
                "multiscale_blur_sigma_px must be finite and > 0".to_string(),
            ));
        }
        if self.retry_feather_radius_px > MAX_FEATHER_RADIUS {
            return Err(HiResError::InvalidConfig(
                "retry_feather_radius_px above MAX_FEATHER_RADIUS".to_string(),
            ));
        }
        self.tile.validate().map_err(HiResError::Tile)?;
        Ok(())
    }
}

/// The quality-policy §4 retry plan: the stronger plan a
/// failed gate retries with, once. Data, not execution — the
/// P2-052 facade owns wiring it into the pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPlan {
    /// Take the hi-res tiled path (always true for the retry —
    /// the P2-050 AC: "retry uses hi-res").
    pub use_hires: bool,
    /// Feather radius the retry's paste-back uses (the wider
    /// feather, [`HiResConfig::retry_feather_radius_px`]).
    pub feather_radius_px: u8,
    /// Run the color-match pass (always true — policy §4).
    pub color_match: bool,
}

/// Decide the §4 retry: `None` when already retried (the
/// policy retries a failed gate exactly once), otherwise the
/// stronger plan — hi-res tiled LaMa + wider feather +
/// color-match — whatever the mask area (a failed gate means
/// the first pass failed; the retry does not re-check the
/// area threshold).
pub fn retry_plan(already_retried: bool, config: &HiResConfig) -> Option<RetryPlan> {
    if already_retried {
        return None;
    }
    Some(RetryPlan {
        use_hires: true,
        feather_radius_px: config.retry_feather_radius_px,
        color_match: true,
    })
}

/// Count the masked pixels (`>= 128`) in a mask.
pub fn mask_area_px(mask: &GrayImage) -> u64 {
    mask.pixels().filter(|p| p[0] >= MASK_THRESHOLD).count() as u64
}

/// The bounding box of the masked pixels, or `None` for an
/// empty mask. The box is the tile planner's input for the
/// hi-res pass.
pub fn mask_bbox(mask: &GrayImage) -> Option<BoundingBox> {
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for (x, y, p) in mask.enumerate_pixels() {
        if p[0] >= MASK_THRESHOLD {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    if x0 == u32::MAX {
        return None;
    }
    Some(BoundingBox {
        x: x0,
        y: y0,
        width: x1 - x0 + 1,
        height: y1 - y0 + 1,
    })
}

/// Whether the mask takes the hi-res tiled path on the first
/// pass: its area exceeds the configured threshold (strictly
/// greater — a mask exactly at the threshold stays
/// single-pass; the retry still covers it if the gate fails).
pub fn needs_hires(mask: &GrayImage, config: &HiResConfig) -> bool {
    mask_area_px(mask) > config.mask_area_threshold_px
}

/// Check dims against the P2-006 caps (the `composite.rs`
/// precedent) and return the pixel count.
fn checked_area(width: u32, height: u32) -> Result<u64, HiResError> {
    if width == 0 || width > MAX_REGION_DIMENSION || height == 0 || height > MAX_REGION_DIMENSION {
        return Err(HiResError::EmptyImage(width, height));
    }
    let area = u64::from(width) * u64::from(height);
    if area > MAX_REGION_PIXELS {
        return Err(HiResError::EmptyImage(width, height));
    }
    Ok(area)
}

fn check_shapes(
    low: &RgbImage,
    high: &RgbImage,
    mask: &GrayImage,
) -> Result<(u32, u32), HiResError> {
    let (w, h) = low.dimensions();
    checked_area(w, h)?;
    if high.dimensions() != (w, h) {
        return Err(HiResError::ShapeMismatch(high.width(), high.height(), w, h));
    }
    if mask.dimensions() != (w, h) {
        return Err(HiResError::ShapeMismatch(mask.width(), mask.height(), w, h));
    }
    Ok((w, h))
}

/// Multi-scale blend (ADR-0112 §3): inside the mask, the low
/// frequency of `low` plus the high frequency of `high` —
/// `out = blur(low, sigma) + (high - blur(high, sigma))`;
/// outside the mask, `low` unchanged. Both inputs are fills
/// already composited with the original outside the mask, so
/// the outside pixels agree there.
///
/// The tone-transfer property is exact on flat inputs: where
/// both fills are flat, the interior comes out at `low`'s
/// tone (the blur of a flat fill is itself) while detail in
/// `high` survives (the unit tests pin both). NOT wired into
/// [`run_hires`] — both measured low-frequency sources
/// (single-pass 24.83 dB, coarse-tiled 25.84 dB) carry the
/// dark-drag artifact on the strip fixture and blending either
/// in costs 8–18 dB against the tiled 43.72 dB. A future caller
/// must meet the admission yardstick (blended `>=` tiled −
/// 1 dB on the strip fixture) before wiring it.
pub fn blend_multiscale(
    low: &RgbImage,
    high: &RgbImage,
    mask: &GrayImage,
    sigma: f32,
) -> Result<RgbImage, HiResError> {
    if !sigma.is_finite() || sigma <= 0.0 {
        return Err(HiResError::InvalidConfig(
            "multiscale blur sigma must be finite and > 0".to_string(),
        ));
    }
    let (w, h) = check_shapes(low, high, mask)?;
    let low_blur = imageops::blur(low, sigma);
    let high_blur = imageops::blur(high, sigma);
    let mut out = RgbImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x, y)[0] >= MASK_THRESHOLD {
                let mut px = [0u8; 3];
                for (c, slot) in px.iter_mut().enumerate() {
                    let v = low_blur.get_pixel(x, y)[c] as f32
                        + (high.get_pixel(x, y)[c] as f32 - high_blur.get_pixel(x, y)[c] as f32);
                    *slot = v.clamp(0.0, 255.0).round() as u8;
                }
                out.put_pixel(x, y, Rgb(px));
            } else {
                out.put_pixel(x, y, *low.get_pixel(x, y));
            }
        }
    }
    Ok(out)
}

/// The result of one hi-res run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiResResult {
    /// The pasted-back image at the original size.
    pub image: RgbImage,
    /// Tiles actually run (== the plan's tile count; 0 for an
    /// empty mask).
    pub tiles_run: usize,
    /// Estimated peak bytes from the tile engine (0 for an
    /// empty mask).
    pub peak_bytes: u64,
    /// Masked pixels in the input mask.
    pub mask_area_px: u64,
}

/// Run the hi-res tiled pass: plan the mask bbox into fine
/// tiles, fill them through `run_tile` (production: the LaMa
/// inpainter), then color-match and paste back with the
/// caller-supplied configs — the pipeline order fill →
/// match_color → composite (ADR-0111). The multi-scale blend
/// is NOT applied (ADR-0112 §3). An empty mask returns the
/// image unchanged with zero tiles run. Deterministic (FR-D-06).
pub fn run_hires(
    image: &RgbImage,
    mask: &GrayImage,
    config: &HiResConfig,
    composite: &CompositeConfig,
    color_match: &ColorMatchConfig,
    run_tile: impl Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError>,
) -> Result<HiResResult, HiResError> {
    config.validate()?;
    composite.validate()?;
    color_match.validate()?;
    let (w, h) = image.dimensions();
    checked_area(w, h)?;
    if mask.dimensions() != (w, h) {
        return Err(HiResError::ShapeMismatch(mask.width(), mask.height(), w, h));
    }
    let area = mask_area_px(mask);
    let Some(bbox) = mask_bbox(mask) else {
        return Ok(HiResResult {
            image: image.clone(),
            tiles_run: 0,
            peak_bytes: 0,
            mask_area_px: 0,
        });
    };
    let plan = plan_tiles(w, h, std::slice::from_ref(&bbox), &config.tile)?;
    let engine_config = TileEngineConfig::from_tile_config(&config.tile);
    let tiled = execute_tile_plan(image, mask, &plan, &engine_config, run_tile)?;
    let matched = match_color(&tiled.image, mask, color_match)?;
    let pasted = paste_back(image, &matched, mask, composite)?;
    Ok(HiResResult {
        image: pasted,
        tiles_run: plan.tiles.len(),
        peak_bytes: tiled.peak_bytes,
        mask_area_px: area,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composite::max_boundary_step;
    use image::{GrayImage, Luma, Rgb, RgbImage};

    fn cfg() -> HiResConfig {
        HiResConfig::default()
    }

    /// A 256x256 vertical gradient 110 → 150 with a 600x40
    /// strip mark at (212,500) — the P2-046 strip shape, scaled
    /// down. (The unit tests use small images; the real-model
    /// strip lives in `tests/hires.rs`.)
    fn gradient(w: u32, h: u32) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            let v = (110.0 + 40.0 * y as f32 / (h - 1) as f32) as u8;
            for x in 0..w {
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

    /// A fake tile function: every tile comes back a solid
    /// colour, whatever it held (the P2-046 precedent).
    fn solid_tile(
        fill: [u8; 3],
    ) -> impl Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError> {
        move |tile: &RgbImage, _mask: &GrayImage| {
            Ok(RgbImage::from_pixel(tile.width(), tile.height(), Rgb(fill)))
        }
    }

    /// A fake tile function: every tile comes back with a
    /// ±20 checker added (mean 0, so `match_color` leaves the
    /// tone alone — the checker survives into the paste-back,
    /// where the feather radius visibly changes the output).
    fn checker_tile() -> impl Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError> {
        move |tile: &RgbImage, _mask: &GrayImage| {
            let mut out = tile.clone();
            for (x, y, p) in out.enumerate_pixels_mut() {
                let d = if (x + y) % 2 == 0 { 20i32 } else { -20i32 };
                let mut px = [0u8; 3];
                for c in 0..3 {
                    px[c] = (p[c] as i32 + d).clamp(0, 255) as u8;
                }
                *p = Rgb(px);
            }
            Ok(out)
        }
    }

    /// A fake tile function: every tile comes back unchanged
    /// (the fill is the original — the chain must then be a
    /// near-identity, and the manual-chain test is exact).
    fn identity_tile() -> impl Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError> {
        move |tile: &RgbImage, _mask: &GrayImage| Ok(tile.clone())
    }

    #[test]
    fn config_defaults_and_validation() {
        let c = HiResConfig::default();
        assert_eq!(c.mask_area_threshold_px, DEFAULT_MASK_AREA_THRESHOLD_PX);
        assert_eq!(c.mask_area_threshold_px, 16_384);
        assert_eq!(c.tile.tile_size, DEFAULT_HIRES_TILE_SIZE);
        assert_eq!(c.tile.tile_size, 512);
        assert_eq!(c.tile.overlap, TileConfig::default().overlap);
        assert_eq!(c.tile.blend_margin, TileConfig::default().blend_margin);
        assert_eq!(c.multiscale_blur_sigma_px, DEFAULT_MULTISCALE_BLUR_SIGMA_PX);
        assert_eq!(c.retry_feather_radius_px, DEFAULT_RETRY_FEATHER_RADIUS_PX);
        assert_eq!(c.retry_feather_radius_px, 8);
        assert!(c.validate().is_ok());
        // A zero threshold routes nothing — invalid.
        let bad = HiResConfig {
            mask_area_threshold_px: 0,
            ..c
        };
        assert!(matches!(bad.validate(), Err(HiResError::InvalidConfig(_))));
        // A non-positive or NaN blur sigma is invalid.
        for sigma in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let bad = HiResConfig {
                multiscale_blur_sigma_px: sigma,
                ..c
            };
            assert!(
                matches!(bad.validate(), Err(HiResError::InvalidConfig(_))),
                "sigma {sigma} must fail validation"
            );
        }
        // A retry feather above the 64 px cap is invalid.
        let bad = HiResConfig {
            retry_feather_radius_px: MAX_FEATHER_RADIUS + 1,
            ..c
        };
        assert!(matches!(bad.validate(), Err(HiResError::InvalidConfig(_))));
        // A broken tile config fails too (overlap >= size).
        let bad = HiResConfig {
            tile: TileConfig {
                tile_size: 64,
                overlap: 64,
                blend_margin: 32,
            },
            ..c
        };
        assert!(matches!(bad.validate(), Err(HiResError::Tile(_))));
    }

    #[test]
    fn mask_area_px_counts_thresholded_pixels() {
        let mut mask = GrayImage::new(4, 4);
        // 127 is unmasked, 128 is masked (the 128 boundary).
        mask.put_pixel(0, 0, Luma([127]));
        mask.put_pixel(1, 0, Luma([128]));
        mask.put_pixel(2, 0, Luma([255]));
        assert_eq!(mask_area_px(&mask), 2);
        assert_eq!(mask_area_px(&GrayImage::new(8, 8)), 0);
    }

    #[test]
    fn mask_bbox_none_and_exact() {
        assert_eq!(mask_bbox(&GrayImage::new(8, 8)), None);
        let mask = rect_mask(64, 64, 10, 20, 30, 40);
        assert_eq!(
            mask_bbox(&mask),
            Some(BoundingBox {
                x: 10,
                y: 20,
                width: 20,
                height: 20,
            })
        );
        // A single masked pixel at (0,0) is a 1x1 box, not None.
        let mut single = GrayImage::new(8, 8);
        single.put_pixel(0, 0, Luma([255]));
        assert_eq!(
            mask_bbox(&single),
            Some(BoundingBox {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            })
        );
        // A single masked pixel elsewhere.
        let mut single = GrayImage::new(8, 8);
        single.put_pixel(7, 7, Luma([255]));
        assert_eq!(
            mask_bbox(&single),
            Some(BoundingBox {
                x: 7,
                y: 7,
                width: 1,
                height: 1,
            })
        );
    }

    #[test]
    fn needs_hires_boundary_is_strict() {
        let c = HiResConfig::default();
        // Exactly at the threshold: NOT hi-res (strict >).
        let at = rect_mask(256, 256, 0, 0, 128, 128);
        assert_eq!(mask_area_px(&at), 16_384);
        assert!(!needs_hires(&at, &c));
        // One pixel over: hi-res.
        let mut over = at.clone();
        over.put_pixel(200, 200, Luma([255]));
        assert_eq!(mask_area_px(&over), 16_385);
        assert!(needs_hires(&over, &c));
        // Below: not hi-res.
        let under = rect_mask(256, 256, 0, 0, 64, 64);
        assert_eq!(mask_area_px(&under), 4_096);
        assert!(!needs_hires(&under, &c));
    }

    #[test]
    fn retry_plan_once_only() {
        let c = HiResConfig::default();
        let plan = retry_plan(false, &c).expect("first failure must retry");
        assert!(plan.use_hires, "the retry ALWAYS uses hi-res (the AC)");
        assert_eq!(plan.feather_radius_px, DEFAULT_RETRY_FEATHER_RADIUS_PX);
        assert_eq!(plan.feather_radius_px, 8);
        assert!(plan.color_match, "policy §4 names the color-match pass");
        // Already retried: no second retry — the policy retries once.
        assert_eq!(retry_plan(true, &c), None);
    }

    #[test]
    fn blend_empty_mask_returns_low() {
        let low = gradient(64, 64);
        let high = RgbImage::from_pixel(64, 64, Rgb([200, 200, 200]));
        let mask = GrayImage::new(64, 64);
        let out = blend_multiscale(&low, &high, &mask, 16.0).expect("blend");
        assert_eq!(out, low);
    }

    #[test]
    fn blend_identical_inputs_is_identity() {
        let img = gradient(64, 64);
        let mask = rect_mask(64, 64, 10, 10, 54, 54);
        let out = blend_multiscale(&img, &img, &mask, 16.0).expect("blend");
        assert_eq!(out, img, "low == high must blend to the input exactly");
    }

    #[test]
    fn blend_transfers_low_frequency_tone() {
        // Low is flat 116, high is flat 126: where both are
        // flat the interior must come out at LOW's tone (the
        // blur of a flat fill is itself), not high's.
        let low = RgbImage::from_pixel(256, 256, Rgb([116, 116, 116]));
        let high = RgbImage::from_pixel(256, 256, Rgb([126, 126, 126]));
        let mask = rect_mask(256, 256, 96, 96, 160, 160);
        let out = blend_multiscale(&low, &high, &mask, 8.0).expect("blend");
        // Interior, eroded 24 px from the mask edge (past the
        // blur's reach): exactly low's tone.
        for y in 120..136 {
            for x in 120..136 {
                assert_eq!(
                    *out.get_pixel(x, y),
                    Rgb([116, 116, 116]),
                    "flat-flat interior must carry low's tone"
                );
            }
        }
        // Outside the mask: low unchanged.
        assert_eq!(*out.get_pixel(0, 0), Rgb([116, 116, 116]));
    }

    #[test]
    fn blend_keeps_high_frequency_detail() {
        // Low is flat 116; high is a 2 px checker 116±20 inside
        // the mask (mean 116, so the tone already agrees). The
        // blend must keep the checker's detail, not flatten it
        // to low.
        let low = RgbImage::from_pixel(256, 256, Rgb([116, 116, 116]));
        let mut high = low.clone();
        for y in 96..160 {
            for x in 96..160 {
                let v = if (x + y) % 2 == 0 { 136u8 } else { 96u8 };
                high.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let mask = rect_mask(256, 256, 96, 96, 160, 160);
        let out = blend_multiscale(&low, &high, &mask, 8.0).expect("blend");
        // Interior checker: the blend is low_blur (116) +
        // (high - blur(high)); blur(high) ≈ 116 in the
        // interior, so the output ≈ high, ±2 for blur residue.
        for y in 120..136 {
            for x in 120..136 {
                let got = out.get_pixel(x, y)[0] as i32;
                let want = high.get_pixel(x, y)[0] as i32;
                assert!(
                    (got - want).abs() <= 2,
                    "checker detail at ({x},{y}): got {got}, want {want}"
                );
            }
        }
    }

    #[test]
    fn blend_is_deterministic() {
        let low = gradient(128, 128);
        let mut high = low.clone();
        for y in 40..88 {
            for x in 40..88 {
                high.put_pixel(x, y, Rgb([200, 200, 200]));
            }
        }
        let mask = rect_mask(128, 128, 40, 40, 88, 88);
        let first = blend_multiscale(&low, &high, &mask, 16.0).expect("blend 1");
        let second = blend_multiscale(&low, &high, &mask, 16.0).expect("blend 2");
        assert_eq!(first, second);
    }

    #[test]
    fn blend_shape_errors() {
        let low = RgbImage::new(64, 64);
        let high = RgbImage::new(32, 64);
        let mask = GrayImage::new(64, 64);
        assert!(matches!(
            blend_multiscale(&low, &high, &mask, 16.0),
            Err(HiResError::ShapeMismatch(..))
        ));
        let bad_mask = GrayImage::new(64, 32);
        assert!(matches!(
            blend_multiscale(&low, &low, &bad_mask, 16.0),
            Err(HiResError::ShapeMismatch(..))
        ));
        assert!(matches!(
            blend_multiscale(&low, &low, &mask, 0.0),
            Err(HiResError::InvalidConfig(_))
        ));
    }

    #[test]
    fn run_hires_empty_mask_returns_original() {
        let image = gradient(256, 256);
        let mask = GrayImage::new(256, 256);
        let out = run_hires(
            &image,
            &mask,
            &cfg(),
            &CompositeConfig::default(),
            &ColorMatchConfig::default(),
            solid_tile([7, 7, 7]),
        )
        .expect("empty mask must run");
        assert_eq!(out.image, image);
        assert_eq!(out.tiles_run, 0);
        assert_eq!(out.peak_bytes, 0);
        assert_eq!(out.mask_area_px, 0);
    }

    #[test]
    fn run_hires_matches_manual_chain() {
        // The identity tile fn makes the tiled fill == the
        // original, so the chain is exactly: tile → match_color
        // → paste_back, each called directly in the test. The
        // run must equal the manual composition bit-for-bit.
        let image = gradient(256, 256);
        let mask = rect_mask(256, 256, 100, 100, 200, 140);
        let config = cfg();
        let composite = CompositeConfig::default();
        let color_match = ColorMatchConfig::default();
        let out = run_hires(
            &image,
            &mask,
            &config,
            &composite,
            &color_match,
            identity_tile(),
        )
        .expect("run");
        assert_eq!(out.mask_area_px, 100 * 40);
        assert_eq!(out.tiles_run, 1, "100x40 bbox fits one 512 tile");
        assert!(out.peak_bytes > 0);
        // Manual chain with the same configs.
        let bbox = mask_bbox(&mask).expect("bbox");
        let plan = plan_tiles(256, 256, std::slice::from_ref(&bbox), &config.tile).expect("plan");
        let engine_config = TileEngineConfig::from_tile_config(&config.tile);
        let tiled = execute_tile_plan(&image, &mask, &plan, &engine_config, identity_tile())
            .expect("manual tile");
        let matched = match_color(&tiled.image, &mask, &color_match).expect("manual match");
        let pasted = paste_back(&image, &matched, &mask, &composite).expect("manual paste");
        assert_eq!(
            out.image, pasted,
            "run_hires must equal the manual chain exactly"
        );
        // The identity fill + match_color + feather keeps the
        // image near-identical: the worst pixel moves by at
        // most the match_color shift on this gradient (a few
        // levels), never a hard step.
        let step = max_boundary_step(&out.image, &mask).expect("step");
        assert!(
            step <= 8,
            "boundary step {step} must stay small, got {step}"
        );
    }

    #[test]
    fn run_hires_retry_configs_match_manual_chain() {
        // Same wiring proof with the retry's configs (wider
        // feather 8): the plan's feather must flow into the
        // paste-back, so the manual chain with feather 8 must
        // equal the run — and differ from the feather-3 run.
        // The checker tile fn keeps a mean-0 detail that
        // `match_color` cannot remove, so the feather radius
        // visibly changes the output (an identity fill would
        // round to the same bytes under both radii — the
        // match_color shift there is sub-level after blending).
        let image = gradient(256, 256);
        let mask = rect_mask(256, 256, 100, 100, 200, 140);
        let config = cfg();
        let plan = retry_plan(false, &config).expect("retry plan");
        let composite = CompositeConfig {
            feather_radius_px: plan.feather_radius_px,
            ..CompositeConfig::default()
        };
        let color_match = ColorMatchConfig::default();
        let out = run_hires(
            &image,
            &mask,
            &config,
            &composite,
            &color_match,
            checker_tile(),
        )
        .expect("run");
        let bbox = mask_bbox(&mask).expect("bbox");
        let plan_tiles_ =
            plan_tiles(256, 256, std::slice::from_ref(&bbox), &config.tile).expect("plan");
        let engine_config = TileEngineConfig::from_tile_config(&config.tile);
        let tiled = execute_tile_plan(&image, &mask, &plan_tiles_, &engine_config, checker_tile())
            .expect("manual tile");
        let matched = match_color(&tiled.image, &mask, &color_match).expect("manual match");
        let pasted = paste_back(&image, &matched, &mask, &composite).expect("manual paste");
        assert_eq!(
            out.image, pasted,
            "retry-config run must equal its manual chain"
        );
        // And the wider feather changes the output vs the
        // default feather-3 run (the config flows through).
        let default_out = run_hires(
            &image,
            &mask,
            &config,
            &CompositeConfig::default(),
            &color_match,
            checker_tile(),
        )
        .expect("default run");
        assert_ne!(
            out.image, default_out.image,
            "feather 8 must change the output vs feather 3"
        );
    }

    #[test]
    fn run_hires_is_deterministic() {
        let image = gradient(256, 256);
        let mask = rect_mask(256, 256, 100, 100, 200, 140);
        let first = run_hires(
            &image,
            &mask,
            &cfg(),
            &CompositeConfig::default(),
            &ColorMatchConfig::default(),
            solid_tile([77, 77, 77]),
        )
        .expect("run 1");
        let second = run_hires(
            &image,
            &mask,
            &cfg(),
            &CompositeConfig::default(),
            &ColorMatchConfig::default(),
            solid_tile([77, 77, 77]),
        )
        .expect("run 2");
        assert_eq!(first, second);
    }

    #[test]
    fn run_hires_shape_errors() {
        let image = gradient(256, 256);
        let bad_mask = GrayImage::new(128, 256);
        let err = run_hires(
            &image,
            &bad_mask,
            &cfg(),
            &CompositeConfig::default(),
            &ColorMatchConfig::default(),
            solid_tile([7, 7, 7]),
        )
        .expect_err("mask dims must fail");
        assert!(matches!(err, HiResError::ShapeMismatch(..)), "{err:?}");
        let bad_config = HiResConfig {
            mask_area_threshold_px: 0,
            ..cfg()
        };
        let mask = rect_mask(256, 256, 100, 100, 200, 140);
        let err = run_hires(
            &image,
            &mask,
            &bad_config,
            &CompositeConfig::default(),
            &ColorMatchConfig::default(),
            solid_tile([7, 7, 7]),
        )
        .expect_err("bad config must fail");
        assert!(matches!(err, HiResError::InvalidConfig(_)), "{err:?}");
    }
}
