//! detag-engine::hints — user hint regions (P2-090, FR-D-03, FR-J-01).
//!
//! The wire schema for `POST /v1/jobs` `hints[]` (documented in the
//! api-spec): each hint is one shape the user drew over the image.
//!
//! ```json
//! { "type": "box", "coords": [10, 20, 120, 40], "label": "logo" }
//! { "type": "polygon", "coords": [[10, 20], [130, 20], [130, 60], [10, 60]] }
//! ```
//!
//! - `box`: `coords` is exactly `[x, y, width, height]` in pixels;
//!   `width` / `height` are `>= 1` (mirrors [`RegionShape::Box`]).
//! - `polygon`: `coords` is `[[x, y], ...]`, at least 3 points
//!   (mirrors [`RegionShape::Polygon`]; no duplicated closing point).
//! - `label`: optional free text, at most 128 chars. It is a UI
//!   annotation only — it never affects the mask.
//! - At most [`MAX_HINTS`] hints per request; an empty list is valid
//!   (manual mode with no hints is an empty mask, not an error).
//!
//! [`validate_hints`] checks every hint against the image dimensions.
//! Any failure is a [`HintError`], which maps to
//! `AppError::InvalidHints` (PF-2008, 400) at the API boundary —
//! the specific reason stays in the engine error (logs / tests),
//! the served detail stays the variant's static safe detail.
//!
//! This ticket is schema + validation only. The hint → mask
//! conversion is P2-091; no production caller exists yet (job
//! creation is still the 501 stub), so nothing is wired into the
//! pipeline here.
//!
//! # Hint → mask (P2-091, FR-D-03)
//!
//! [`hints_to_mask`] converts a validated hints list into the
//! decoded-space binary mask the pipeline inpaints under:
//!
//! 1. The hints are validated against the ORIGINAL dims
//!    ([`validate_hints`]) — a hint is drawn on the file as
//!    stored, so it lives in original space (spaces.rs, ADR-0085).
//! 2. Each hint's geometry is converted original → decoded with
//!    the [`AppliedTransform`] `normalize_orientation` applied
//!    ([`spaces::Box2::to_decoded`] / [`spaces::Pt::to_decoded`]);
//!    a hint outside the original image fails closed instead of
//!    being silently clipped (the P2-017 no-silent-clamp rule).
//! 3. The decoded shapes are rasterized into one row-major
//!    `Vec<bool>` ([`pipeline::rasterize_region`] — the same
//!    box fill + even-odd scanline polygon the Plan stage uses,
//!    so a hint and a detection of the same shape cover the same
//!    pixels); overlapping hints union (OR), they never erase.
//! 4. The mask is dilated by the policy radius (LInf square,
//!    [`morphology::dilate_mask`]) — the caller passes the
//!    radius, and the policy default is
//!    `MorphologyConfig::default().dilate_radius` (2 px, ADR-0081:
//!    the metric-fairness band). Radius 0 skips the dilation.
//!
//! The result is the same mask form the morphology / feather /
//! Plan stages speak, so it round-trips through the P2-012 RLE
//! codec unchanged. The merge that consumes this mask is P2-092
//! (`crate::merge` — the pipeline's `prepare` OR-s it with the
//! detection mask per mode); job creation is still the 501 stub,
//! so the engine is the only caller so far.

use detag_core::error::{AppError, FieldError};
use serde::{Deserialize, Serialize};

use crate::morphology::{dilate_mask, MorphologyError};
use crate::orientation::AppliedTransform;
use crate::pipeline::rasterize_region;
use crate::region::{
    Point, Region, RegionKind, RegionShape, MAX_REGION_DIMENSION, MAX_REGION_PIXELS,
};
use crate::spaces::{Box2, Decoded, Original, Pt, SpaceError};

/// Maximum hints per request (spec: max 50).
pub const MAX_HINTS: usize = 50;

/// Maximum `label` length in chars (ADR decision, this ticket).
pub const MAX_LABEL_CHARS: usize = 128;

/// One user-drawn hint region, as sent on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Hint {
    /// Axis-aligned rectangle: `coords` is `[x, y, width, height]`.
    Box {
        /// `[x, y, width, height]` in pixels.
        coords: [u32; 4],
        /// Optional UI annotation; never affects the mask.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Closed polygon: `coords` is `[[x, y], ...]`, at least 3 points.
    Polygon {
        /// Vertices in order (clockwise or counter-clockwise).
        coords: Vec<[u32; 2]>,
        /// Optional UI annotation; never affects the mask.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

impl Hint {
    /// The hint's label, if any.
    pub fn label(&self) -> Option<&str> {
        match self {
            Hint::Box { label, .. } | Hint::Polygon { label, .. } => label.as_deref(),
        }
    }

    /// The [`RegionShape`] this hint describes (bounds already
    /// validated by [`validate_hints`]; this does not re-check).
    pub fn to_region_shape(&self) -> RegionShape {
        match self {
            Hint::Box { coords, .. } => RegionShape::Box {
                x: coords[0],
                y: coords[1],
                width: coords[2],
                height: coords[3],
            },
            Hint::Polygon { coords, .. } => RegionShape::Polygon {
                points: coords
                    .iter()
                    .map(|&[x, y]| crate::region::Point { x, y })
                    .collect(),
            },
        }
    }
}

/// Why a hints list failed validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HintError {
    /// More than [`MAX_HINTS`] hints in one request.
    #[error("too many hints: got {got}, max is {MAX_HINTS}")]
    TooManyHints {
        /// How many hints were sent.
        got: usize,
    },
    /// A box has a zero width or height.
    #[error("hint {index}: box has zero width or height")]
    BoxEmpty {
        /// Index of the offending hint.
        index: usize,
    },
    /// A box extends past the image edge.
    #[error(
        "hint {index}: box [{x},{y} {width}x{height}] exceeds image {image_width}x{image_height}"
    )]
    BoxOutOfBounds {
        /// Index of the offending hint.
        index: usize,
        /// Box left edge.
        x: u32,
        /// Box top edge.
        y: u32,
        /// Box width.
        width: u32,
        /// Box height.
        height: u32,
        /// Image width.
        image_width: u32,
        /// Image height.
        image_height: u32,
    },
    /// A polygon has fewer than 3 points.
    #[error("hint {index}: polygon needs at least 3 points, got {got}")]
    PolygonTooFewPoints {
        /// Index of the offending hint.
        index: usize,
        /// How many points were given.
        got: usize,
    },
    /// A polygon point lies outside the image.
    #[error("hint {index}: polygon point {point_index} [{x},{y}] is outside image {image_width}x{image_height}")]
    PointOutOfBounds {
        /// Index of the offending hint.
        index: usize,
        /// Index of the offending point.
        point_index: usize,
        /// Point x.
        x: u32,
        /// Point y.
        y: u32,
        /// Image width.
        image_width: u32,
        /// Image height.
        image_height: u32,
    },
    /// A label is longer than [`MAX_LABEL_CHARS`] chars.
    #[error("hint {index}: label is {got} chars, max is {MAX_LABEL_CHARS}")]
    LabelTooLong {
        /// Index of the offending hint.
        index: usize,
        /// Label length in chars.
        got: usize,
    },
}

impl From<HintError> for AppError {
    fn from(_: HintError) -> Self {
        AppError::InvalidHints
    }
}

impl HintError {
    /// The web-facing field error for this failure (P2-093,
    /// FR-D-03): one entry, in the api-spec's `field_errors`
    /// shape (`{field, code, message}`), so the console can
    /// highlight the exact input instead of a bare "invalid
    /// hints". Field paths are JSON-pointer-ish (`hints[2]`
    /// `.coords` / `.label` / `coords[1]`); codes are stable
    /// per rule; messages are generic — they never echo the
    /// offending value (the api-spec convention). The first
    /// failure wins, matching [`validate_hints`].
    pub fn field_error(&self) -> FieldError {
        match self {
            HintError::TooManyHints { .. } => {
                FieldError::new("hints", "too_many_hints", "at most 50 hints per request")
            }
            HintError::BoxEmpty { index } => FieldError::new(
                format!("hints[{index}].coords"),
                "box_empty",
                "box must have non-zero width and height",
            ),
            HintError::BoxOutOfBounds { index, .. } => FieldError::new(
                format!("hints[{index}].coords"),
                "box_out_of_bounds",
                "box must lie inside the image",
            ),
            HintError::PolygonTooFewPoints { index, .. } => FieldError::new(
                format!("hints[{index}].coords"),
                "polygon_too_few_points",
                "polygon needs at least 3 points",
            ),
            HintError::PointOutOfBounds {
                index, point_index, ..
            } => FieldError::new(
                format!("hints[{index}].coords[{point_index}]"),
                "point_out_of_bounds",
                "point must lie inside the image",
            ),
            HintError::LabelTooLong { index, .. } => FieldError::new(
                format!("hints[{index}].label"),
                "label_too_long",
                "label must be at most 128 characters",
            ),
        }
    }
}

/// Validate a hints list against the image dimensions.
///
/// Checks, in order: the 50-hint cap, then per hint (in list order)
/// the label length, the shape bounds, and — for polygons — the
/// point count and every point. The first failure wins; an empty
/// list is valid.
pub fn validate_hints(
    hints: &[Hint],
    image_width: u32,
    image_height: u32,
) -> Result<(), HintError> {
    if hints.len() > MAX_HINTS {
        return Err(HintError::TooManyHints { got: hints.len() });
    }
    for (index, hint) in hints.iter().enumerate() {
        if let Some(label) = hint.label() {
            let len = label.chars().count();
            if len > MAX_LABEL_CHARS {
                return Err(HintError::LabelTooLong { index, got: len });
            }
        }
        match hint {
            Hint::Box { coords, .. } => {
                let [x, y, width, height] = *coords;
                if width == 0 || height == 0 {
                    return Err(HintError::BoxEmpty { index });
                }
                if x.checked_add(width).is_none_or(|end| end > image_width)
                    || y.checked_add(height).is_none_or(|end| end > image_height)
                {
                    return Err(HintError::BoxOutOfBounds {
                        index,
                        x,
                        y,
                        width,
                        height,
                        image_width,
                        image_height,
                    });
                }
            }
            Hint::Polygon { coords, .. } => {
                if coords.len() < 3 {
                    return Err(HintError::PolygonTooFewPoints {
                        index,
                        got: coords.len(),
                    });
                }
                for (point_index, &[x, y]) in coords.iter().enumerate() {
                    if x >= image_width || y >= image_height {
                        return Err(HintError::PointOutOfBounds {
                            index,
                            point_index,
                            x,
                            y,
                            image_width,
                            image_height,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

/// Why a hint → mask conversion failed. No panics: every
/// rejection is a value. (No `Clone`: the wrapped [`SpaceError`]
/// and [`MorphologyError`] do not derive it, and this error is
/// never cloned — `PartialEq` is what the tests need.)
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum HintMaskError {
    /// A hint failed validation against the original dims.
    #[error("hint validation failed: {0}")]
    InvalidHints(#[from] HintError),
    /// The original or decoded dims are outside the P2-006 caps
    /// (1..=8000 per side, <= 64 MP) — checked BEFORE any mask
    /// allocation, so a bogus dim can never reserve gigabytes.
    #[error("mask dims {0}x{1} are outside 1..=8000 per side or exceed 64 MP")]
    InvalidDims(u32, u32),
    /// A hint's geometry lies outside the original image, so the
    /// original → decoded conversion cannot run (fail closed, no
    /// silent clamp — the P2-017 rule).
    #[error("hint geometry is outside the image: {0}")]
    OutsideImage(#[from] SpaceError),
    /// The policy dilation failed (radius over the cap).
    #[error("mask dilation failed: {0}")]
    Morphology(#[from] MorphologyError),
    /// Rasterization failed — unreachable for a validated hint
    /// (the converted shape is inside the decoded image by
    /// construction), kept as a typed error so the conversion
    /// never panics on a shape the rasterizer rejects.
    #[error("hint rasterization failed: {0}")]
    Rasterize(String),
}

/// Fail-closed dims check against the P2-006 caps (shared with
/// the RLE codec and the morphology ops, so the three can never
/// disagree about what "in bounds" means).
fn check_dims(width: u32, height: u32) -> Result<(), HintMaskError> {
    if width == 0 || width > MAX_REGION_DIMENSION || height == 0 || height > MAX_REGION_DIMENSION {
        return Err(HintMaskError::InvalidDims(width, height));
    }
    if u64::from(width) * u64::from(height) > MAX_REGION_PIXELS {
        return Err(HintMaskError::InvalidDims(width, height));
    }
    Ok(())
}

/// Convert one validated hint into the decoded-space [`Region`]
/// it covers (P2-092, FR-D-03): the same original → decoded
/// conversion [`hints_to_mask`] uses, as a region instead of mask
/// pixels — so the merge (`crate::merge`) can rank a hint against
/// detections by precedence. The region carries `kind: Hint`,
/// confidence `1.0` (the user stated it, the model did not guess
/// it) and no source model. The caller validates first
/// ([`validate_hints`]); a hint the transform cannot place fails
/// closed here, never silently clipped.
pub fn hint_to_region(
    hint: &Hint,
    transform: AppliedTransform,
    orig_width: u32,
    orig_height: u32,
) -> Result<Region, HintMaskError> {
    let shape = hint_to_decoded_shape(hint, transform, orig_width, orig_height)?;
    Ok(Region {
        shape,
        kind: RegionKind::Hint,
        confidence: 1.0,
        source_model: None,
    })
}

/// Convert one validated hint from original space into the
/// decoded-space [`RegionShape`] it covers: a box maps as a box
/// ([`Box2::to_decoded`]), a polygon maps point by point
/// ([`Pt::to_decoded`]) — both through the same
/// [`AppliedTransform`] the intake applied, so a rotated JPEG's
/// hint lands on the rotated pixels, never on the stored ones.
fn hint_to_decoded_shape(
    hint: &Hint,
    transform: AppliedTransform,
    orig_width: u32,
    orig_height: u32,
) -> Result<RegionShape, HintMaskError> {
    match hint {
        Hint::Box { coords, .. } => {
            let [x, y, width, height] = *coords;
            let decoded: Box2<Decoded> = Box2::<Original>::new(x, y, width, height)?.to_decoded(
                transform,
                orig_width,
                orig_height,
            )?;
            Ok(RegionShape::Box {
                x: decoded.x,
                y: decoded.y,
                width: decoded.width,
                height: decoded.height,
            })
        }
        Hint::Polygon { coords, .. } => {
            let mut points = Vec::with_capacity(coords.len());
            for &[x, y] in coords {
                let p = Pt::<Original>::new(x, y).to_decoded(transform, orig_width, orig_height)?;
                points.push(Point { x: p.x, y: p.y });
            }
            Ok(RegionShape::Polygon { points })
        }
    }
}

/// Convert validated hints into the decoded-space binary mask
/// (`true` = remove), row-major over `decoded_width ×
/// decoded_height`, dilated by `dilate_radius` (LInf square).
///
/// The hints live in ORIGINAL space (drawn on the file as
/// stored); `transform` is the [`AppliedTransform`]
/// `normalize_orientation` applied, `orig_width`/`orig_height`
/// the stored dims, `decoded_width`/`decoded_height` the
/// post-normalization dims (swapped for EXIF 5–8). Validation
/// runs against the ORIGINAL dims first, so a hint outside the
/// stored image is a [`HintError`], never a conversion surprise;
/// the conversion then fails closed on any geometry the transform
/// cannot place ([`HintMaskError::OutsideImage`]).
///
/// An empty hints list is an empty mask — and dilation keeps it
/// empty (the morphology short-circuit), so manual mode with no
/// hints inpaints nothing. Overlapping hints union; the label
/// never affects the mask (P2-090). The policy dilation radius
/// is `MorphologyConfig::default().dilate_radius` (2 px,
/// ADR-0081); pass `0` to skip dilation.
pub fn hints_to_mask(
    hints: &[Hint],
    transform: AppliedTransform,
    orig_width: u32,
    orig_height: u32,
    decoded_width: u32,
    decoded_height: u32,
    dilate_radius: u8,
) -> Result<Vec<bool>, HintMaskError> {
    check_dims(orig_width, orig_height)?;
    check_dims(decoded_width, decoded_height)?;
    validate_hints(hints, orig_width, orig_height)?;
    let mut mask = vec![false; decoded_width as usize * decoded_height as usize];
    for hint in hints {
        let shape = hint_to_decoded_shape(hint, transform, orig_width, orig_height)?;
        rasterize_region(&shape, decoded_width, decoded_height, &mut mask)
            .map_err(|e| HintMaskError::Rasterize(e.to_string()))?;
    }
    if dilate_radius > 0 {
        mask = dilate_mask(&mask, decoded_width, decoded_height, dilate_radius)?;
    }
    Ok(mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_hint(x: u32, y: u32, w: u32, h: u32) -> Hint {
        Hint::Box {
            coords: [x, y, w, h],
            label: None,
        }
    }

    fn poly_hint(points: &[[u32; 2]]) -> Hint {
        Hint::Polygon {
            coords: points.to_vec(),
            label: None,
        }
    }

    #[test]
    fn valid_box_and_polygon_pass() {
        let hints = vec![
            box_hint(10, 20, 120, 40),
            poly_hint(&[[10, 20], [130, 20], [130, 60], [10, 60]]),
        ];
        assert!(validate_hints(&hints, 640, 480).is_ok());
    }

    #[test]
    fn box_exactly_at_edge_passes() {
        // x + width == image_width is in bounds (right edge inclusive
        // of the last covered pixel, exclusive of the image edge).
        assert!(validate_hints(&[box_hint(520, 0, 120, 480)], 640, 480).is_ok());
    }

    #[test]
    fn empty_list_passes() {
        assert!(validate_hints(&[], 640, 480).is_ok());
    }

    #[test]
    fn box_out_of_bounds_fails() {
        let err = validate_hints(&[box_hint(600, 0, 120, 40)], 640, 480).unwrap_err();
        assert_eq!(
            err,
            HintError::BoxOutOfBounds {
                index: 0,
                x: 600,
                y: 0,
                width: 120,
                height: 40,
                image_width: 640,
                image_height: 480,
            }
        );
    }

    #[test]
    fn box_zero_size_fails() {
        assert_eq!(
            validate_hints(&[box_hint(0, 0, 0, 40)], 640, 480).unwrap_err(),
            HintError::BoxEmpty { index: 0 }
        );
        assert_eq!(
            validate_hints(&[box_hint(0, 0, 40, 0)], 640, 480).unwrap_err(),
            HintError::BoxEmpty { index: 0 }
        );
    }

    #[test]
    fn polygon_too_few_points_fails() {
        assert_eq!(
            validate_hints(&[poly_hint(&[[10, 20], [30, 40]])], 640, 480).unwrap_err(),
            HintError::PolygonTooFewPoints { index: 0, got: 2 }
        );
    }

    #[test]
    fn polygon_point_outside_fails() {
        let err =
            validate_hints(&[poly_hint(&[[10, 20], [640, 20], [130, 60]])], 640, 480).unwrap_err();
        assert_eq!(
            err,
            HintError::PointOutOfBounds {
                index: 0,
                point_index: 1,
                x: 640,
                y: 20,
                image_width: 640,
                image_height: 480,
            }
        );
    }

    #[test]
    fn fifty_hints_pass_fifty_one_fails() {
        let fifty: Vec<Hint> = (0..50).map(|i| box_hint(i, 0, 1, 1)).collect();
        assert!(validate_hints(&fifty, 640, 480).is_ok());
        let mut fifty_one = fifty.clone();
        fifty_one.push(box_hint(0, 0, 1, 1));
        assert_eq!(
            validate_hints(&fifty_one, 640, 480).unwrap_err(),
            HintError::TooManyHints { got: 51 }
        );
    }

    #[test]
    fn label_too_long_fails() {
        let hint = Hint::Box {
            coords: [0, 0, 10, 10],
            label: Some("x".repeat(MAX_LABEL_CHARS + 1)),
        };
        assert_eq!(
            validate_hints(&[hint], 640, 480).unwrap_err(),
            HintError::LabelTooLong {
                index: 0,
                got: MAX_LABEL_CHARS + 1
            }
        );
    }

    /// P2-093: every failure maps to exactly the documented
    /// field error — field path, stable code, generic message
    /// (never the offending value).
    #[test]
    fn field_error_shapes_are_the_documented_contract() {
        let cases = [
            (
                HintError::TooManyHints { got: 51 },
                "hints",
                "too_many_hints",
                "at most 50 hints per request",
            ),
            (
                HintError::BoxEmpty { index: 2 },
                "hints[2].coords",
                "box_empty",
                "box must have non-zero width and height",
            ),
            (
                HintError::BoxOutOfBounds {
                    index: 1,
                    x: 90,
                    y: 90,
                    width: 20,
                    height: 20,
                    image_width: 100,
                    image_height: 100,
                },
                "hints[1].coords",
                "box_out_of_bounds",
                "box must lie inside the image",
            ),
            (
                HintError::PolygonTooFewPoints { index: 0, got: 2 },
                "hints[0].coords",
                "polygon_too_few_points",
                "polygon needs at least 3 points",
            ),
            (
                HintError::PointOutOfBounds {
                    index: 3,
                    point_index: 1,
                    x: 500,
                    y: 10,
                    image_width: 100,
                    image_height: 100,
                },
                "hints[3].coords[1]",
                "point_out_of_bounds",
                "point must lie inside the image",
            ),
            (
                HintError::LabelTooLong { index: 0, got: 129 },
                "hints[0].label",
                "label_too_long",
                "label must be at most 128 characters",
            ),
        ];
        for (err, field, code, message) in cases {
            let fe = err.field_error();
            assert_eq!(fe.field, field, "{err:?}");
            assert_eq!(fe.code, code, "{err:?}");
            assert_eq!(fe.message, message, "{err:?}");
        }
    }

    #[test]
    fn wire_json_round_trips() {
        let hints = vec![
            Hint::Box {
                coords: [10, 20, 120, 40],
                label: Some("logo".to_string()),
            },
            poly_hint(&[[10, 20], [130, 20], [130, 60], [10, 60]]),
        ];
        let json = serde_json::to_value(&hints).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"type": "box", "coords": [10, 20, 120, 40], "label": "logo"},
                {"type": "polygon", "coords": [[10, 20], [130, 20], [130, 60], [10, 60]]},
            ])
        );
        let back: Vec<Hint> = serde_json::from_value(json).unwrap();
        assert_eq!(back, hints);
        assert!(validate_hints(&back, 640, 480).is_ok());
    }

    #[test]
    fn unknown_type_rejected_by_serde() {
        let err = serde_json::from_value::<Vec<Hint>>(
            serde_json::json!([{"type": "circle", "coords": [10, 20, 5]}]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown variant"));
    }

    #[test]
    fn hint_error_maps_to_pf_2008() {
        let err = HintError::TooManyHints { got: 51 };
        let app: AppError = err.into();
        assert_eq!(app.code(), "PF-2008");
        assert_eq!(app.status(), 400);
    }

    #[test]
    fn to_region_shape_matches_region() {
        let shape = box_hint(10, 20, 120, 40).to_region_shape();
        assert_eq!(
            shape,
            RegionShape::Box {
                x: 10,
                y: 20,
                width: 120,
                height: 40
            }
        );
        let shape = poly_hint(&[[1, 2], [3, 4], [5, 6]]).to_region_shape();
        assert_eq!(
            shape,
            RegionShape::Polygon {
                points: vec![
                    crate::region::Point { x: 1, y: 2 },
                    crate::region::Point { x: 3, y: 4 },
                    crate::region::Point { x: 5, y: 6 },
                ]
            }
        );
    }

    // --- P2-091: hint → mask conversion (golden pixels) ----------

    use crate::morphology::{MorphologyConfig, MAX_MORPH_RADIUS};
    use crate::rle::{decode_rle, encode_rle};

    /// Render a mask as rows of `#`/`.`, for readable golden
    /// failures (the morphology.rs precedent).
    fn show(mask: &[bool], width: u32) -> String {
        mask.chunks(width as usize)
            .map(|row| {
                row.iter()
                    .map(|&p| if p { '#' } else { '.' })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Identity transform, decoded dims == original dims.
    fn mask_identity(hints: &[Hint], width: u32, height: u32, dilate: u8) -> Vec<bool> {
        hints_to_mask(
            hints,
            AppliedTransform::Identity,
            width,
            height,
            width,
            height,
            dilate,
        )
        .expect("identity conversion converts")
    }

    #[test]
    fn box_rasterizes_exact_golden_radius_0() {
        // Box (1,1,2,2) on 8x6 fills exactly its rect — the AC's
        // golden pixels, no dilation.
        let mask = mask_identity(&[box_hint(1, 1, 2, 2)], 8, 6, 0);
        assert_eq!(
            show(&mask, 8),
            ["........", ".##.....", ".##.....", "........", "........", "........",].join("\n")
        );
    }

    #[test]
    fn box_dilated_by_policy_radius_golden() {
        // The same box dilated by the policy radius
        // (MorphologyConfig default, 2 px — ADR-0081) grows 2 px
        // in every direction (LInf square), clipped to the image.
        let radius = MorphologyConfig::default().dilate_radius;
        assert_eq!(radius, 2, "the policy radius is 2 px");
        let mask = mask_identity(&[box_hint(1, 1, 2, 2)], 8, 6, radius);
        assert_eq!(
            show(&mask, 8),
            ["#####...", "#####...", "#####...", "#####...", "#####...", "........",].join("\n")
        );
    }

    #[test]
    fn polygon_rectangle_golden_pins_centre_rule() {
        // A polygon through pixel CENTRES (1,1),(3,1),(3,3),(1,3)
        // fills the pixel centres strictly inside: rows 1-3,
        // cols 2-3 — NOT the box (1,1,2,2) fill. The scanline
        // rule (pipeline::rasterize_polygon) includes the top and
        // bottom vertex rows, so the polygon is one row taller
        // and one column right of the box with the same vertices.
        // This golden pins that the hint path reuses the Plan
        // stage's rasterizer instead of inventing its own.
        let mask = mask_identity(&[poly_hint(&[[1, 1], [3, 1], [3, 3], [1, 3]])], 8, 6, 0);
        assert_eq!(
            show(&mask, 8),
            ["........", "..##....", "..##....", "..##....", "........", "........",].join("\n")
        );
    }

    #[test]
    fn polygon_triangle_golden() {
        // Right triangle (1,1),(5,1),(1,5) on 8x6: the even-odd
        // scanline fill shrinks one pixel per row down the
        // hypotenuse (hand-computed from rasterize_polygon: row
        // y fills ceil(x_left)..=floor(x_right) on the centre
        // line yc = y + 0.5).
        let mask = mask_identity(&[poly_hint(&[[1, 1], [5, 1], [1, 5]])], 8, 6, 0);
        assert_eq!(
            show(&mask, 8),
            ["........", "..####..", "..###...", "..##....", "..#.....", "........",].join("\n")
        );
    }

    #[test]
    fn union_of_two_overlapping_hints() {
        // Overlapping hints OR — the second hint never erases the
        // first's pixels.
        let mask = mask_identity(&[box_hint(0, 0, 2, 2), box_hint(1, 1, 2, 2)], 4, 4, 0);
        assert_eq!(show(&mask, 4), ["##..", "###.", ".##.", "...."].join("\n"));
    }

    #[test]
    fn dilation_clips_at_image_edge() {
        // A 1 px box in the corner dilated by 2 stays inside the
        // image — the structuring element is clipped, never
        // wrapped or extended past the edge.
        let mask = mask_identity(&[box_hint(0, 0, 1, 1)], 5, 5, 2);
        assert_eq!(
            show(&mask, 5),
            ["###..", "###..", "###..", ".....", "....."].join("\n")
        );
    }

    #[test]
    fn empty_hints_is_empty_mask_even_dilated() {
        // Manual mode with no hints is an empty mask, not an
        // error — and dilation keeps it empty (the morphology
        // short-circuit: dilating nothing inpaints nothing).
        let mask = mask_identity(&[], 4, 4, 2);
        assert!(mask.iter().all(|&p| !p));
        assert_eq!(mask.len(), 16);
    }

    #[test]
    fn flip_horizontal_maps_box() {
        // FlipHorizontal (EXIF 2) on 8x6: (x, y) -> (W-1-x, y),
        // so box (1,1,2,2) lands at x = 5..7, y = 1..3.
        let mask = hints_to_mask(
            &[box_hint(1, 1, 2, 2)],
            AppliedTransform::FlipHorizontal,
            8,
            6,
            8,
            6,
            0,
        )
        .expect("flip converts");
        assert_eq!(
            show(&mask, 8),
            ["........", ".....##.", ".....##.", "........", "........", "........",].join("\n")
        );
    }

    #[test]
    fn rotate90_maps_box_to_decoded_space() {
        // EXIF 6 (rotate 90° CW) on a 6x4 original: the decoded
        // image is 4x6, and (x, y) -> (H-1-y, x). Box (0,0,2,1)
        // maps to decoded x = 3, y = 0..2, w = 1, h = 2 — the
        // dim swap is the conversion, not a silent rescale.
        let mask = hints_to_mask(
            &[box_hint(0, 0, 2, 1)],
            AppliedTransform::Rotate90,
            6,
            4,
            4,
            6,
            0,
        )
        .expect("rotate90 converts");
        assert_eq!(
            show(&mask, 4),
            ["...#", "...#", "....", "....", "....", "...."].join("\n")
        );
    }

    #[test]
    fn rotate90_maps_polygon_points() {
        // The same EXIF 6 map, point by point: triangle
        // (0,0),(2,0),(0,2) becomes (3,0),(3,2),(1,0) in the
        // 4x6 decoded space, and the scanline fill follows the
        // mapped vertices.
        let mask = hints_to_mask(
            &[poly_hint(&[[0, 0], [2, 0], [0, 2]])],
            AppliedTransform::Rotate90,
            6,
            4,
            4,
            6,
            0,
        )
        .expect("rotate90 converts");
        assert_eq!(
            show(&mask, 4),
            ["..##", "...#", "....", "....", "....", "...."].join("\n")
        );
    }

    #[test]
    fn hint_outside_original_dims_fails() {
        // Validation runs against the ORIGINAL dims first: a box
        // past the stored edge is a HintError, never a
        // conversion surprise.
        let err = hints_to_mask(
            &[box_hint(5, 0, 2, 1)],
            AppliedTransform::Identity,
            6,
            4,
            6,
            4,
            0,
        )
        .unwrap_err();
        assert_eq!(
            err,
            HintMaskError::InvalidHints(HintError::BoxOutOfBounds {
                index: 0,
                x: 5,
                y: 0,
                width: 2,
                height: 1,
                image_width: 6,
                image_height: 4,
            })
        );
    }

    #[test]
    fn too_many_hints_fails() {
        let hints: Vec<Hint> = (0..51).map(|i| box_hint(i % 6, 0, 1, 1)).collect();
        let err = hints_to_mask(&hints, AppliedTransform::Identity, 6, 4, 6, 4, 0).unwrap_err();
        assert_eq!(
            err,
            HintMaskError::InvalidHints(HintError::TooManyHints { got: 51 })
        );
    }

    #[test]
    fn invalid_decoded_dims_fail_closed() {
        // Dims are checked BEFORE any mask allocation: zero or
        // over-cap dims fail, so a bogus dim can never reserve
        // gigabytes.
        for (w, h) in [(0, 4), (4, 0), (8001, 4), (4, 8001)] {
            let err = hints_to_mask(&[], AppliedTransform::Identity, 6, 4, w, h, 0).unwrap_err();
            assert_eq!(err, HintMaskError::InvalidDims(w, h), "dims {w}x{h}");
        }
    }

    #[test]
    fn radius_above_cap_fails() {
        let err = hints_to_mask(
            &[box_hint(0, 0, 1, 1)],
            AppliedTransform::Identity,
            4,
            4,
            4,
            4,
            65,
        )
        .unwrap_err();
        assert_eq!(
            err,
            HintMaskError::Morphology(MorphologyError::RadiusTooLarge(65, MAX_MORPH_RADIUS))
        );
    }

    #[test]
    fn mask_rle_roundtrips_canonical() {
        // The mask speaks the P2-012 wire form: the box (1,1,2,2)
        // mask encodes to the canonical runs [9,2,6,2,29]
        // (row-major: 9 bg, 2 fg, 6 bg, 2 fg, 29 bg = 48 px) and
        // decodes back bit-for-bit — the form P2-092's merge and
        // the RegionSet path consume.
        let mask = mask_identity(&[box_hint(1, 1, 2, 2)], 8, 6, 0);
        let runs = encode_rle(&mask, 8, 6).expect("encodes");
        assert_eq!(runs, vec![9, 2, 6, 2, 29]);
        assert_eq!(decode_rle(&runs, 8, 6).expect("decodes"), mask);
    }
}
