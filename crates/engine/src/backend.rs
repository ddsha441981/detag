//! P2-052 (ADR-0114): backend selection policy — LaMa primary,
//! Telea fallback.
//!
//! The policy decides which inpainter fills a hole, from the hole
//! shape, the image resolution, and operator flags — nothing
//! else. It is a pure function: it loads no model, runs no
//! inference, and reads no global state, so it is unit-testable
//! without a model file and deterministic by construction
//! (FR-D-06 — a unit test pins double-call equality).
//!
//! Rules, in priority order (ADR-0114 §3):
//! 1. An explicit operator force (`BackendFlags::force`, the
//!    future P2-084 CLI `--backend` flag) wins over availability
//!    AND geometry — the caller fails closed if the forced
//!    backend cannot run.
//! 2. An empty mask needs no fill: the available backend,
//!    preferring LaMa.
//! 3. LaMa unavailable: the hole must pass the fallback's honest
//!    geometry gate (`FallbackConfig` — max fill distance, then
//!    ring stddev) to take Telea; otherwise NO backend is viable
//!    and the decision is `backend: None`, so the caller fails
//!    the job as `quality_failed` with the reason instead of
//!    running a doomed fill (quality policy §1.4).
//! 4. LaMa available: LaMa — the primary. LaMa attempts every
//!    hole; its failure mode is absence, not geometry.
//!
//! Resolution enters the decision as the image dimensions plus
//! the mask area, recorded on the decision for the report. It
//! does NOT change the backend in v1: the probe measured Telea
//! at ~9 µs per masked pixel with no cost cliff (worst measured:
//! an 810k-px hole in 7.5 s, about one LaMa single-pass), and
//! LaMa's cost is resolution-independent (fixed-512 per tile).
//! If a future hole shows a cliff, the time/RSS budget ticket
//! (P2-054) owns the gate — not this policy.
//!
//! No caller yet: the E2.8 facade (P2-081+) owns wiring (the
//! P2-003–P2-021 parse-only precedent). The tile engine's tile
//! fn is still fixed at `InpaintError` (ADR-0109 §2) — wiring
//! the fallback as a tile fn is the facade's problem, not this
//! ticket's; this ticket is the POLICY only.

use image::{GrayImage, RgbImage};

use crate::fallback::{boundary_stddev, hole_max_distance, FallbackConfig, FallbackError};
use crate::hires::mask_area_px;

/// The two inpaint backends (FR-D-05: LaMa-class ONNX inpainting
/// with an in-house diffusion fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    /// The LaMa ONNX runner (P2-045) — the primary.
    Lama,
    /// The in-house Telea fast-marching fallback (P2-047).
    Telea,
}

impl Backend {
    /// The short name used in reports and logs.
    pub fn name(&self) -> &'static str {
        match self {
            Backend::Lama => "lama",
            Backend::Telea => "telea",
        }
    }
}

/// Why [`choose_backend`] picked this backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendReason {
    /// An explicit operator force (`BackendFlags::force`).
    Forced,
    /// The mask is empty — nothing to fill.
    EmptyMask,
    /// LaMa is the primary and is available.
    Primary,
    /// LaMa is unavailable and the hole is inside the
    /// fallback's honest gate.
    LamaUnavailable,
}

/// The backend-selection decision for one (image, mask) pair.
#[derive(Debug, Clone, PartialEq)]
pub struct BackendDecision {
    /// The backend to run, or `None` when no backend can
    /// honestly attempt this hole (LaMa unavailable AND the
    /// hole fails the fallback's geometry gate). The caller
    /// fails the job as `quality_failed` with [`Self::reason`]
    /// instead of running a doomed fill.
    pub backend: Option<Backend>,
    /// Why this backend (or why none). The `Unavailable`
    /// reasons name the failed check and the measured values.
    pub reason: String,
    /// The `BackendReason` behind [`Self::reason`] (`None`
    /// when no backend is viable).
    pub reason_code: Option<BackendReason>,
    /// Deepest hole pixel's distance to known content in px
    /// (the FMM arrival time; 0 when the mask is empty,
    /// infinity when the mask covers the whole image).
    pub max_fill_distance_px: f32,
    /// Grey-level stddev of the known ring around the mask
    /// (0 when the mask is empty or the ring is empty).
    pub boundary_stddev: f32,
    /// Masked pixels.
    pub mask_area_px: u64,
    /// The image resolution the decision was taken at.
    pub resolution: (u32, u32),
}

/// Errors from [`choose_backend`]: bad shapes, a bad gate
/// config, or a geometry computation failure. None of these is
/// a "no viable backend" verdict — that is a successful
/// decision with `backend: None`, not an error.
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    /// The input image has a zero dimension.
    #[error("cannot select a backend for an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The mask dimensions differ from the image dimensions.
    #[error("mask {0}x{1} does not match image {2}x{3}")]
    ShapeMismatch(u32, u32, u32, u32),
    /// The fallback config breaks a structural invariant.
    #[error("invalid backend config: {0}")]
    InvalidConfig(String),
    /// A geometry signal failed to compute.
    #[error("geometry error: {0}")]
    Geometry(#[from] FallbackError),
}

/// Operator flags for [`choose_backend`].
///
/// The facade/CLI determines `lama_available` (by attempting
/// the LaMa factory or checking the registry) and passes it
/// in, so the policy stays pure and unit-testable. The future
/// P2-084 CLI `--backend` flag maps to `force`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendFlags {
    /// LaMa is present (model file pinned + runtime builds).
    pub lama_available: bool,
    /// Explicit operator override. Wins over availability AND
    /// geometry — the caller fails closed if the forced
    /// backend cannot run.
    pub force: Option<Backend>,
}

impl Default for BackendFlags {
    fn default() -> Self {
        Self {
            lama_available: true,
            force: None,
        }
    }
}

/// Pick the inpainter for one (image, mask) pair: LaMa primary,
/// Telea fallback (FR-D-05). See the module docs for the rules.
///
/// The geometry gate is the fallback's own (`FallbackConfig` —
/// the thresholds live in exactly one place, so the policy can
/// never drift from the gate it enforces). `resolution` enters
/// via the image dimensions and is recorded on the decision;
/// it changes no rule in v1 (module docs).
pub fn choose_backend(
    image: &RgbImage,
    mask: &GrayImage,
    flags: &BackendFlags,
    fallback_config: &FallbackConfig,
) -> Result<BackendDecision, BackendError> {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return Err(BackendError::EmptyImage(w, h));
    }
    let (mw, mh) = mask.dimensions();
    if (mw, mh) != (w, h) {
        return Err(BackendError::ShapeMismatch(mw, mh, w, h));
    }
    fallback_config.validate().map_err(|e| match e {
        FallbackError::InvalidConfig(msg) => BackendError::InvalidConfig(msg),
        other => BackendError::Geometry(other),
    })?;

    let area = mask_area_px(mask);
    let max_dist = hole_max_distance(mask)?;
    let stddev = boundary_stddev(image, mask)?;

    let base = BackendDecision {
        backend: None,
        reason: String::new(),
        reason_code: None,
        max_fill_distance_px: max_dist,
        boundary_stddev: stddev,
        mask_area_px: area,
        resolution: (w, h),
    };

    // Rule 1 — an explicit force wins over everything.
    if let Some(forced) = flags.force {
        return Ok(BackendDecision {
            backend: Some(forced),
            reason: format!("forced to {} by operator flag", forced.name()),
            reason_code: Some(BackendReason::Forced),
            ..base
        });
    }

    // Rule 2 — an empty mask needs no fill: the available
    // backend, preferring LaMa.
    if area == 0 {
        let backend = if flags.lama_available {
            Backend::Lama
        } else {
            Backend::Telea
        };
        return Ok(BackendDecision {
            backend: Some(backend),
            reason: format!(
                "empty mask — nothing to fill; {} is the available backend",
                backend.name()
            ),
            reason_code: Some(BackendReason::EmptyMask),
            ..base
        });
    }

    // Rule 3 — LaMa unavailable: the hole must pass the
    // fallback's honest geometry gate, else no backend is
    // viable.
    if !flags.lama_available {
        if max_dist > fallback_config.max_fill_distance_px {
            return Ok(BackendDecision {
                backend: None,
                reason: format!(
                    "LaMa unavailable and hole too deep for the fallback \
                     (max_fill_distance {max_dist:.1} px > \
                     {:.1} px)",
                    fallback_config.max_fill_distance_px
                ),
                reason_code: None,
                ..base
            });
        }
        if stddev > fallback_config.max_boundary_stddev {
            return Ok(BackendDecision {
                backend: None,
                reason: format!(
                    "LaMa unavailable and ring too textured for the fallback \
                     (boundary_stddev {stddev:.2} > {:.2})",
                    fallback_config.max_boundary_stddev
                ),
                reason_code: None,
                ..base
            });
        }
        return Ok(BackendDecision {
            backend: Some(Backend::Telea),
            reason: "LaMa unavailable; hole within the fallback's honest gate".to_string(),
            reason_code: Some(BackendReason::LamaUnavailable),
            ..base
        });
    }

    // Rule 4 — LaMa available: the primary, whatever the hole.
    Ok(BackendDecision {
        backend: Some(Backend::Lama),
        reason: "LaMa is the primary backend (ADR-0114)".to_string(),
        reason_code: Some(BackendReason::Primary),
        ..base
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Luma, Rgb};

    fn flags(lama_available: bool) -> BackendFlags {
        BackendFlags {
            lama_available,
            force: None,
        }
    }

    fn image_64() -> RgbImage {
        RgbImage::from_pixel(64, 64, Rgb([200, 200, 200]))
    }

    fn empty_mask_64() -> GrayImage {
        GrayImage::new(64, 64)
    }

    /// A 16x16 hole in a flat image (max distance 8 px, ring
    /// stddev 0 — well inside the fallback's gate).
    fn narrow_hole() -> (RgbImage, GrayImage) {
        let image = image_64();
        let mut mask = GrayImage::new(64, 64);
        for y in 24..40 {
            for x in 24..40 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        (image, mask)
    }

    /// A 56-px-tall full-width band (max distance 28 px — inside
    /// the gate) whose ring is half black / half white
    /// (stddev ~127 — far outside the gate): the stddev leg
    /// alone must refuse it.
    fn textured_ring() -> (RgbImage, GrayImage) {
        let mut image = RgbImage::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                let v = if x < 32 { 0 } else { 255 };
                image.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let mut mask = GrayImage::new(64, 64);
        for y in 4..60 {
            for x in 4..60 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        (image, mask)
    }

    /// A full-width 62-px-tall band (max distance 31 px — inside
    /// the gate) on a flat image, for the distance leg: the
    /// config below tightens the distance threshold to 16 px,
    /// so this hole must refuse on distance alone.
    fn deep_hole() -> (RgbImage, GrayImage) {
        let image = image_64();
        let mut mask = GrayImage::new(64, 64);
        for y in 1..63 {
            for x in 0..64 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        (image, mask)
    }

    #[test]
    fn lama_available_returns_lama_on_a_narrow_hole() {
        let (image, mask) = narrow_hole();
        let d = choose_backend(&image, &mask, &flags(true), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, Some(Backend::Lama));
        assert_eq!(d.reason_code, Some(BackendReason::Primary));
        assert_eq!(d.mask_area_px, 256);
        assert_eq!(d.resolution, (64, 64));
        // A 16x16 hole: the deepest pixel is 8 grid steps from
        // the edge; the Eikonal solve lands just under that
        // (7.66) — assert the range, not the approximation.
        assert!((7.0..=8.0).contains(&d.max_fill_distance_px));
        assert_eq!(d.boundary_stddev, 0.0);
    }

    #[test]
    fn lama_available_returns_lama_even_on_a_deep_hole() {
        // LaMa attempts every hole (rule 4): a 112-px-deep band
        // still selects LaMa when it is available.
        let (image, mask) = deep_hole();
        let d = choose_backend(&image, &mask, &flags(true), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, Some(Backend::Lama));
        assert_eq!(d.reason_code, Some(BackendReason::Primary));
        assert!(d.max_fill_distance_px > 16.0);
    }

    #[test]
    fn lama_unavailable_narrow_hole_returns_telea() {
        let (image, mask) = narrow_hole();
        let d = choose_backend(&image, &mask, &flags(false), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, Some(Backend::Telea));
        assert_eq!(d.reason_code, Some(BackendReason::LamaUnavailable));
    }

    #[test]
    fn lama_unavailable_deep_hole_is_unavailable() {
        // Tighten the distance gate to 16 px: the 31-px-deep
        // hole must refuse on distance alone.
        let config = FallbackConfig {
            max_fill_distance_px: 16.0,
            ..FallbackConfig::default()
        };
        let (image, mask) = deep_hole();
        let d =
            choose_backend(&image, &mask, &flags(false), &config).expect("decision must compute");
        assert_eq!(d.backend, None);
        assert_eq!(d.reason_code, None);
        assert!(d.reason.contains("too deep"), "reason: {}", d.reason);
        assert!(d.reason.contains("31.0"), "reason: {}", d.reason);
    }

    #[test]
    fn lama_unavailable_textured_ring_is_unavailable() {
        let (image, mask) = textured_ring();
        let d = choose_backend(&image, &mask, &flags(false), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, None);
        assert_eq!(d.reason_code, None);
        assert!(d.reason.contains("too textured"), "reason: {}", d.reason);
        assert!(d.boundary_stddev > 100.0);
    }

    #[test]
    fn full_mask_unavailable_is_unavailable() {
        // A full mask has no known pixels: max distance is
        // infinite, so the geometry gate refuses it.
        let image = image_64();
        let mut mask = GrayImage::new(64, 64);
        for y in 0..64 {
            for x in 0..64 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        let d = choose_backend(&image, &mask, &flags(false), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, None);
        assert!(d.max_fill_distance_px.is_infinite());
    }

    #[test]
    fn empty_mask_returns_the_available_backend() {
        let image = image_64();
        let mask = empty_mask_64();
        let d = choose_backend(&image, &mask, &flags(true), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, Some(Backend::Lama));
        assert_eq!(d.reason_code, Some(BackendReason::EmptyMask));
        assert_eq!(d.mask_area_px, 0);
        let d = choose_backend(&image, &mask, &flags(false), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, Some(Backend::Telea));
        assert_eq!(d.reason_code, Some(BackendReason::EmptyMask));
    }

    #[test]
    fn force_wins_over_availability_and_geometry() {
        let (image, mask) = textured_ring();
        // Forced LaMa while LaMa is unavailable and the ring is
        // far too textured: the force still wins (the caller
        // fails closed if the forced backend cannot run).
        let forced_lama = BackendFlags {
            lama_available: false,
            force: Some(Backend::Lama),
        };
        let d = choose_backend(&image, &mask, &forced_lama, &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, Some(Backend::Lama));
        assert_eq!(d.reason_code, Some(BackendReason::Forced));
        // Forced Telea while LaMa is available: the force wins.
        let forced_telea = BackendFlags {
            lama_available: true,
            force: Some(Backend::Telea),
        };
        let d = choose_backend(&image, &mask, &forced_telea, &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(d.backend, Some(Backend::Telea));
        assert_eq!(d.reason_code, Some(BackendReason::Forced));
    }

    #[test]
    fn shape_mismatch_and_empty_image_error() {
        let image = image_64();
        let wrong = GrayImage::new(32, 32);
        let err = choose_backend(&image, &wrong, &flags(true), &FallbackConfig::default())
            .expect_err("shape mismatch must error");
        assert!(matches!(err, BackendError::ShapeMismatch(..)));
        let empty_image = RgbImage::new(0, 0);
        let empty_mask = GrayImage::new(0, 0);
        let err = choose_backend(
            &empty_image,
            &empty_mask,
            &flags(true),
            &FallbackConfig::default(),
        )
        .expect_err("empty image must error");
        assert!(matches!(err, BackendError::EmptyImage(..)));
    }

    #[test]
    fn invalid_gate_config_errors() {
        let (image, mask) = narrow_hole();
        let bad = FallbackConfig {
            radius: 0,
            ..FallbackConfig::default()
        };
        let err = choose_backend(&image, &mask, &flags(true), &bad)
            .expect_err("bad gate config must error");
        assert!(matches!(err, BackendError::InvalidConfig(_)));
    }

    #[test]
    fn decision_is_deterministic() {
        // Pure function of its inputs (FR-D-06): two calls on
        // the same inputs decide identically, bit for bit.
        let (image, mask) = textured_ring();
        let a = choose_backend(&image, &mask, &flags(false), &FallbackConfig::default())
            .expect("decision must compute");
        let b = choose_backend(&image, &mask, &flags(false), &FallbackConfig::default())
            .expect("decision must compute");
        assert_eq!(a, b);
    }

    #[test]
    fn backend_names_are_stable() {
        assert_eq!(Backend::Lama.name(), "lama");
        assert_eq!(Backend::Telea.name(), "telea");
    }
}
