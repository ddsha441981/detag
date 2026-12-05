//! detag-engine::overlay — Overlay-vs-scene classifier (P2-037, FR-D-02).
//!
//! A detected text box is either an OVERLAID mark (a watermark or
//! caption pasted onto the finished image) or SCENE text (text that
//! is part of the depicted scene — a sign, a label, a book cover).
//! Only overlaid marks are removal candidates; scene text must
//! never be masked for inpainting. This classifier scores a box on
//! four heuristics and returns an `is_overlay` decision at a
//! tunable threshold.
//!
//! Design (ADR-0100):
//! * Four features, each `0.0..=1.0`, higher = more overlay-like,
//!   combined as an EQUAL-WEIGHT mean. The weights are deliberately
//!   NOT fitted to the synthetic eval set — fitting four weights to
//!   64 fixtures would be overfitting; weight/threshold tuning is
//!   P2-040's threshold-tuning harness.
//! * `uniformity` — background continuity: the fraction of interior
//!   pixels within ±[`BG_TOL`] of the RING median (the ring is the
//!   box expanded by [`RING_PX`], clipped to the image). An overlaid
//!   mark's local background continues into its surroundings; scene
//!   text's local background is its own surface. Measured on the
//!   synthetic set: overlay mean 0.577, scene mean 0.286.
//! * `edge_excess` — interior edge density MINUS ring edge density
//!   (forward-difference edges, |dx| + |dy| > [`EDGE_THRESH`]),
//!   clamped at 0 and scaled by [`EDGE_EXCESS_SCALE`]. Overlaid
//!   text has sharp glyph edges against a quiet ring; scene text's
//!   edges are softened by scene texture. Measured: overlay mean
//!   0.038 raw (0.38 scaled), scene mean 0.000 — the single
//!   strongest feature on this set. Note the direction: MORE
//!   interior edges than the ring means overlay, not less — the
//!   first probe assumed the opposite and measured it wrong.
//! * `position` — 1.0 when the box centre falls in an ADR-0089 prior
//!   zone (corner 25% x 25% or the bottom 15% band), else 0.0.
//!   The placement grid of the synthetic set is BALANCED across
//!   classes, so position scores exactly chance (0.500) there —
//!   the ablation table shows it honestly. It stays in the score
//!   because real overlay marks ARE corner/bottom biased while
//!   scene text is not; the synthetic set cannot prove that.
//! * `contrast` — |mean(glyph pixels) − mean(background pixels)| /
//!   255, split at ±[`GLYPH_TOL`] from the interior median.
//!   Measured: overlay mean 0.192, scene mean 0.018. The absolute
//!   values are small because the synthetic text templates are
//!   light, semi-transparent text — contrast is a weak feature
//!   here, not a broken one.
//! * `is_overlay = score >= threshold`, threshold from
//!   `PF_ENGINE_OVERLAY_THRESHOLD` (default [`DEFAULT_THRESHOLD`]
//!   = 0.30, the midpoint of the measured class means on the
//!   synthetic set: overlay 0.413, scene 0.201).
//!
//! Measured on the synthetic paired set (32 overlay text fixtures
//! + 32 scene-text fixtures, `pf-eval --overlay`): combined
//!   P 0.6000 / R 0.7500 / F1 0.6667 at the 0.30 default. The
//!   confusion is placement-driven: all 16 corner scene fixtures
//!   score >= 0.30 (the position prior carries them) and the
//!   noise-blocks centre overlays score ~0.11 (no prior, no uniform
//!   background). Per-background accuracy: flat-light 12/16,
//!   flat-dark 11/16, gradient-h 9/16, noise-blocks 8/16. The
//!   ablation table (`docs/eval/overlay-ablation-p2-037.md`) carries
//!   the full numbers, including the combined-without-position row.
//!
//! No caller yet (the pipeline wires the classifier in P2-038+;
//! the P2-003–P2-021 parse-only precedent) — the classifier is
//! proven by unit tests on tiny synthetic images + the eval table,
//! not by a caller. Pure image math: no ONNX model, no ort
//! dependency, so the tests run everywhere (including CI, which
//! has no model file).

use crate::detect::PositionPriors;
use crate::textdet::TextBox;
use image::{GrayImage, RgbImage};
use thiserror::Error;

/// Default `is_overlay` threshold (ADR-0100): the midpoint of the
/// measured class means on the synthetic paired set (overlay 0.413,
/// scene 0.201). Tunable via `PF_ENGINE_OVERLAY_THRESHOLD`.
pub const DEFAULT_THRESHOLD: f32 = 0.30;

/// Ring width in pixels: the surroundings are the box expanded by
/// this much, clipped to the image.
pub const RING_PX: u32 = 8;

/// A pixel counts as background when within this of a median
/// luminance (±16 grey levels).
pub const BG_TOL: u8 = 16;

/// A pixel counts as a glyph when further than this from the
/// interior median luminance (> 32 grey levels).
pub const GLYPH_TOL: u8 = 32;

/// An edge is a forward difference with |dx| + |dy| above this
/// (grey levels). 32 catches anti-aliased glyph edges; 64 (the
/// first probe's value) missed most of them.
pub const EDGE_THRESH: u16 = 32;

/// Edge excess is divided by this before clamping to `0.0..=1.0`:
/// the measured overlay excess tops out at 0.063 on the synthetic
/// set, so 0.10 keeps real signal in the upper half of the range
/// without saturating.
pub const EDGE_EXCESS_SCALE: f32 = 0.10;

/// Equal weight per heuristic (ADR-0100): four features, each
/// `0.0..=1.0`, averaged. Not fitted — see the module docs.
pub const FEATURE_WEIGHT: f32 = 0.25;

/// Failures of the overlay classifier.
#[derive(Debug, Error, PartialEq)]
pub enum OverlayError {
    /// The input image has a zero dimension.
    #[error("cannot classify on an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The box has a zero dimension or lies entirely outside the
    /// image, so there is nothing to measure.
    #[error("cannot classify an empty box ({0}x{1} at {2},{3})")]
    EmptyBox(u32, u32, u32, u32),
    /// The configured threshold is outside `0.0..=1.0`.
    #[error("overlay threshold must be in 0.0..=1.0, got {0}")]
    Threshold(f32),
}

/// Classifier config: the `is_overlay` threshold only. Weights
/// are the fixed equal weights (ADR-0100).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayConfig {
    /// `is_overlay = score >= threshold`, `0.0..=1.0`.
    pub threshold: f32,
}

impl OverlayConfig {
    /// Build with an explicit threshold, validated fail-closed.
    pub fn new(threshold: f32) -> Result<Self, OverlayError> {
        if !(0.0..=1.0).contains(&threshold) {
            return Err(OverlayError::Threshold(threshold));
        }
        Ok(Self { threshold })
    }

    /// The default config (threshold [`DEFAULT_THRESHOLD`]).
    pub fn default_config() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
        }
    }

    /// Build from loaded settings (`PF_ENGINE_OVERLAY_THRESHOLD`).
    pub fn from_settings(settings: &detag_core::config::Settings) -> Result<Self, OverlayError> {
        Self::new(settings.engine_overlay_threshold)
    }
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self::default_config()
    }
}

/// The four heuristic features for one box, each `0.0..=1.0`,
/// higher = more overlay-like.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayFeatures {
    /// Fraction of interior pixels within ±[`BG_TOL`] of the ring
    /// median (background continuity).
    pub uniformity: f32,
    /// Interior edge density minus ring edge density, clamped at
    /// 0 and scaled by [`EDGE_EXCESS_SCALE`].
    pub edge_excess: f32,
    /// 1.0 when the box centre is in an ADR-0089 prior zone,
    /// else 0.0.
    pub position: f32,
    /// |mean(glyph) − mean(background)| / 255.
    pub contrast: f32,
}

impl OverlayFeatures {
    /// The equal-weight mean of the four features (ADR-0100).
    pub fn score(&self) -> f32 {
        FEATURE_WEIGHT * (self.uniformity + self.edge_excess + self.position + self.contrast)
    }
}

/// The classifier's verdict for one box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayScore {
    /// The four measured features.
    pub features: OverlayFeatures,
    /// The equal-weight mean of the features.
    pub score: f32,
    /// `score >= config.threshold`.
    pub is_overlay: bool,
}

/// Score one detected text box on `image` (RGB, decoded space).
/// The box is clamped to the image; a box entirely outside the
/// image (or an empty image) is an error.
pub fn classify(
    image: &RgbImage,
    bbox: &TextBox,
    config: &OverlayConfig,
) -> Result<OverlayScore, OverlayError> {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err(OverlayError::EmptyImage(width, height));
    }
    let gray = image::imageops::grayscale(image);
    let (bx, by, bw, bh) = clamp_box(bbox, width, height).ok_or(OverlayError::EmptyBox(
        bbox.width,
        bbox.height,
        bbox.x,
        bbox.y,
    ))?;
    let features = measure(&gray, (bx, by, bw, bh), (width, height));
    let score = features.score();
    Ok(OverlayScore {
        features,
        score,
        is_overlay: score >= config.threshold,
    })
}

/// Clamp the box to the image; `None` when nothing remains.
fn clamp_box(bbox: &TextBox, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let x0 = bbox.x.min(width);
    let y0 = bbox.y.min(height);
    let x1 = bbox.x.saturating_add(bbox.width).min(width);
    let y1 = bbox.y.saturating_add(bbox.height).min(height);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// Median luminance of a sorted sample (the mean of the two middle
/// values for an even count, matching the research probe).
fn median(sorted: &[u8]) -> f32 {
    debug_assert!(!sorted.is_empty());
    let n = sorted.len();
    if n % 2 == 1 {
        f32::from(sorted[n / 2])
    } else {
        (f32::from(sorted[n / 2 - 1]) + f32::from(sorted[n / 2])) / 2.0
    }
}

fn measure(
    gray: &GrayImage,
    bbox: (u32, u32, u32, u32),
    image_dims: (u32, u32),
) -> OverlayFeatures {
    let (bx, by, bw, bh) = bbox;
    let (width, height) = image_dims;
    // Interior luminances, sorted for the median.
    let mut interior: Vec<u8> = Vec::with_capacity((bw * bh) as usize);
    for y in by..by + bh {
        for x in bx..bx + bw {
            interior.push(gray.get_pixel(x, y)[0]);
        }
    }
    interior.sort_unstable();
    let med = median(&interior);

    // Ring: the box expanded by RING_PX, clipped to the image,
    // minus the box itself. A box covering the whole image has no
    // ring; the interior median stands in for the ring median and
    // the ring edge density is 0.
    let rx0 = bx.saturating_sub(RING_PX);
    let ry0 = by.saturating_sub(RING_PX);
    let rx1 = (bx + bw + RING_PX).min(width);
    let ry1 = (by + bh + RING_PX).min(height);
    let mut ring: Vec<u8> = Vec::new();
    for y in ry0..ry1 {
        for x in rx0..rx1 {
            if x >= bx && x < bx + bw && y >= by && y < by + bh {
                continue;
            }
            ring.push(gray.get_pixel(x, y)[0]);
        }
    }
    let ring_med = if ring.is_empty() {
        med
    } else {
        ring.sort_unstable();
        median(&ring)
    };

    // Uniformity: interior pixels within BG_TOL of the ring median.
    let tol = f32::from(BG_TOL);
    let uniform = interior
        .iter()
        .filter(|v| (f32::from(**v) - ring_med).abs() <= tol)
        .count();
    let uniformity = uniform as f32 / interior.len() as f32;

    // Edge density: forward differences, |dx| + |dy| > EDGE_THRESH.
    let edge_in = edge_density(gray, bx, by, bw, bh, None);
    let edge_ring = edge_density(gray, rx0, ry0, rx1 - rx0, ry1 - ry0, Some((bx, by, bw, bh)));
    let edge_excess = ((edge_in - edge_ring).max(0.0) / EDGE_EXCESS_SCALE).min(1.0);

    // Position: the ADR-0089 prior zones, centre-keyed.
    let priors = PositionPriors::default();
    let position = if priors.in_prior_zone(bx, by, bw, bh, width, height) {
        1.0
    } else {
        0.0
    };

    // Contrast: glyph pixels vs background pixels, split from the
    // interior median (the (BG_TOL, GLYPH_TOL] band counts as
    // neither — anti-aliased edge pixels stay out of both means).
    let glyph_tol = f32::from(GLYPH_TOL);
    let (mut glyph_sum, mut glyph_n) = (0f64, 0u64);
    let (mut bg_sum, mut bg_n) = (0f64, 0u64);
    for v in &interior {
        let d = (f32::from(*v) - med).abs();
        if d > glyph_tol {
            glyph_sum += f64::from(*v);
            glyph_n += 1;
        } else if d <= tol {
            bg_sum += f64::from(*v);
            bg_n += 1;
        }
    }
    let contrast = if glyph_n > 0 && bg_n > 0 {
        ((glyph_sum / glyph_n as f64) - (bg_sum / bg_n as f64)).abs() as f32 / 255.0
    } else {
        0.0
    };

    OverlayFeatures {
        uniformity,
        edge_excess,
        position,
        contrast,
    }
}

/// Fraction of forward-difference edges above [`EDGE_THRESH`] in
/// the rect. When `exclude` is set, origins inside it are skipped
/// (the ring pass: diffs from a ring pixel into the box still
/// count, diffs from inside the box do not).
fn edge_density(
    gray: &GrayImage,
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    exclude: Option<(u32, u32, u32, u32)>,
) -> f32 {
    if w < 2 || h < 2 {
        return 0.0;
    }
    let (ex, ey, ew, eh) = exclude.unwrap_or((0, 0, 0, 0));
    let has_exclude = exclude.is_some();
    let mut strong = 0u64;
    let mut total = 0u64;
    for y in y0..y0 + h - 1 {
        for x in x0..x0 + w - 1 {
            if has_exclude && x >= ex && x < ex + ew && y >= ey && y < ey + eh {
                continue;
            }
            let here = i32::from(gray.get_pixel(x, y)[0]);
            let right = i32::from(gray.get_pixel(x + 1, y)[0]);
            let below = i32::from(gray.get_pixel(x, y + 1)[0]);
            total += 1;
            if (right - here).unsigned_abs() + (below - here).unsigned_abs()
                > u32::from(EDGE_THRESH)
            {
                strong += 1;
            }
        }
    }
    if total == 0 {
        0.0
    } else {
        strong as f32 / total as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    /// A solid-colour image with a darker bar (a fake glyph run)
    /// painted across the box interior.
    fn bar_image(w: u32, h: u32, bg: u8, bar: u8, bbox: (u32, u32, u32, u32)) -> RgbImage {
        let (bx, by, bw, bh) = bbox;
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, Rgb([bg, bg, bg]));
            }
        }
        // Two vertical bars inside the box: glyph-like strokes.
        for y in by..by + bh {
            for x in (bx + 2)..(bx + 5).min(bx + bw) {
                img.put_pixel(x, y, Rgb([bar, bar, bar]));
            }
            for x in (bx + bw - 5)..(bx + bw - 2).min(bx + bw) {
                img.put_pixel(x, y, Rgb([bar, bar, bar]));
            }
        }
        img
    }

    fn textbox(x: u32, y: u32, w: u32, h: u32) -> TextBox {
        TextBox {
            x,
            y,
            width: w,
            height: h,
            score: 1.0,
        }
    }

    #[test]
    fn flat_background_dark_bar_is_overlay() {
        let img = bar_image(100, 60, 200, 20, (10, 10, 40, 20));
        let out =
            classify(&img, &textbox(10, 10, 40, 20), &OverlayConfig::default()).expect("classify");
        // Uniform flat background, sharp dark bars: high uniformity
        // and contrast, centre is not a prior zone (100x60 image,
        // box centre 30,20 — outside the corner/bottom zones).
        assert!(
            out.features.uniformity > 0.8,
            "uniformity {}",
            out.features.uniformity
        );
        assert!(
            out.features.contrast > 0.5,
            "contrast {}",
            out.features.contrast
        );
        assert!(out.is_overlay, "score {}", out.score);
    }

    #[test]
    fn checkerboard_background_is_not_overlay() {
        // Scene-like texture: alternating 40/220 cells everywhere.
        let mut img = RgbImage::new(100, 60);
        for y in 0..60 {
            for x in 0..100 {
                let v = if (x / 8 + y / 8) % 2 == 0 { 40 } else { 220 };
                img.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let out =
            classify(&img, &textbox(10, 10, 40, 20), &OverlayConfig::default()).expect("classify");
        assert!(
            out.features.uniformity < 0.5,
            "uniformity {}",
            out.features.uniformity
        );
        assert!(!out.is_overlay, "score {}", out.score);
    }

    #[test]
    fn position_corner_is_one_centre_is_zero() {
        let img = bar_image(800, 450, 200, 20, (0, 0, 100, 50));
        // Box centre (700, 405): inside the bottom-right corner zone
        // (25% x 25% of 800x450) and the bottom band.
        let corner =
            classify(&img, &textbox(650, 380, 100, 50), &OverlayConfig::default()).expect("corner");
        assert_eq!(corner.features.position, 1.0);
        // Box centre (400, 225): dead centre, no prior zone.
        let centre =
            classify(&img, &textbox(350, 200, 100, 50), &OverlayConfig::default()).expect("centre");
        assert_eq!(centre.features.position, 0.0);
    }

    #[test]
    fn low_contrast_bar_has_low_contrast() {
        let img = bar_image(100, 60, 200, 190, (10, 10, 40, 20));
        let out =
            classify(&img, &textbox(10, 10, 40, 20), &OverlayConfig::default()).expect("classify");
        assert!(
            out.features.contrast < 0.1,
            "contrast {}",
            out.features.contrast
        );
    }

    #[test]
    fn threshold_is_respected() {
        let img = bar_image(100, 60, 200, 20, (10, 10, 40, 20));
        let strict = OverlayConfig::new(0.95).expect("threshold");
        let out = classify(&img, &textbox(10, 10, 40, 20), &strict).expect("classify");
        assert!(!out.is_overlay, "score {}", out.score);
        let loose = OverlayConfig::new(0.0).expect("threshold");
        let out = classify(&img, &textbox(10, 10, 40, 20), &loose).expect("classify");
        assert!(out.is_overlay);
    }

    #[test]
    fn threshold_out_of_range_is_rejected() {
        assert_eq!(OverlayConfig::new(1.5), Err(OverlayError::Threshold(1.5)));
        assert_eq!(OverlayConfig::new(-0.1), Err(OverlayError::Threshold(-0.1)));
    }

    #[test]
    fn config_from_default_settings() {
        let settings = detag_core::config::Settings::default();
        let config = OverlayConfig::from_settings(&settings).expect("settings");
        assert_eq!(config.threshold, DEFAULT_THRESHOLD);
    }

    #[test]
    fn empty_image_is_an_error() {
        let img = RgbImage::new(0, 0);
        assert_eq!(
            classify(&img, &textbox(0, 0, 10, 10), &OverlayConfig::default()),
            Err(OverlayError::EmptyImage(0, 0))
        );
    }

    #[test]
    fn box_outside_image_is_an_error() {
        let img = bar_image(100, 60, 200, 20, (10, 10, 40, 20));
        assert_eq!(
            classify(&img, &textbox(200, 200, 10, 10), &OverlayConfig::default()),
            Err(OverlayError::EmptyBox(10, 10, 200, 200))
        );
    }

    #[test]
    fn box_partly_outside_is_clamped() {
        let img = bar_image(100, 60, 200, 20, (10, 10, 40, 20));
        // Box runs off the right edge; the clamped part still
        // classifies (uniformity stays high on the flat image).
        let out =
            classify(&img, &textbox(80, 10, 40, 20), &OverlayConfig::default()).expect("classify");
        assert!(
            out.features.uniformity > 0.9,
            "uniformity {}",
            out.features.uniformity
        );
    }

    #[test]
    fn perfectly_uniform_interior_scores_one() {
        // No bars at all: a flat interior on a flat image.
        let img = RgbImage::from_fn(50, 50, |_, _| Rgb([200, 200, 200]));
        let out =
            classify(&img, &textbox(10, 10, 20, 20), &OverlayConfig::default()).expect("classify");
        assert_eq!(out.features.uniformity, 1.0);
        assert_eq!(out.features.contrast, 0.0);
        assert_eq!(out.features.edge_excess, 0.0);
    }
}
