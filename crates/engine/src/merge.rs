//! detag-engine::merge — auto + manual merge (P2-092, FR-D-03).
//!
//! How detections and user hints become the removal mask and the
//! reported region list. The ticket spec names three modes:
//!
//! * `Auto` — detections only.
//! * `Manual` — hints only.
//! * `Union` — hints + detections, hints precedence.
//!
//! The API mapping (documented in the api-spec, ADR-0153): the Jobs
//! `mode` `auto` maps to [`MergeMode::Auto`], `manual` maps to
//! [`MergeMode::Union`] — FR-D-03 says manual mode merges hints
//! with automatic detections — and `Manual` (hints-only) has no API
//! mode yet. `detect_only` follows the same merge as the job mode
//! (dry-run parity); `metadata_only` never touches regions.
//!
//! There are TWO merges, not one — and they answer different
//! questions:
//!
//! 1. The MASK merge ([`merge_masks`]): the detection mask (the Plan
//!    stage, dilated by the inpaint band, `EngineParams::dilate_px`)
//!    OR the hint mask ([`hints_to_mask`], dilated by the policy
//!    radius, 2 px, ADR-0081). A hint must never be grown by the 6 px
//!    inpaint band (ADR-0152 §2), so the masks are built separately
//!    and OR-ed — the Plan stage cannot dilate two region sets by
//!    two radii in one call.
//! 2. The REGION merge ([`merge_regions_for_mode`]): the region list
//!    the report and the detections document carry. Overlapping
//!    hint + detection collapse through [`merge_regions`], whose
//!    precedence puts [`RegionKind::Hint`] first — the hint wins the
//!    overlap and the decision records `winner_kind: Hint`.
//!
//! In both merges the result is a union, so precedence never drops
//! a pixel: it shows in the region list and the merge decisions,
//! never by erasing a hint or a detection from the mask. Auto +
//! non-empty hints is an error ([`MergeError::HintsInAutoMode`]) —
//! silently dropping user input would violate the P2-017
//! no-silent-clamp rule, and the API layer rejects the combination
//! first (P2-093); this is the defense-in-depth fail-closed.

use image::GrayImage;
use serde::{Deserialize, Serialize};

use crate::hints::{hint_to_region, validate_hints, Hint, HintError, HintMaskError};
use crate::nms::{merge_regions, MergeDecision, NmsError};
use crate::orientation::AppliedTransform;
use crate::region::Region;

/// How detections and hints merge into the removal set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeMode {
    /// Detections only (the Jobs `mode` `auto`).
    #[default]
    Auto,
    /// Hints only — no API mode maps here yet (ADR-0153).
    Manual,
    /// Hints + detections, hints precedence (the Jobs `mode`
    /// `manual`, FR-D-03).
    Union,
}

impl MergeMode {
    /// The stable wire name (`"auto"` / `"manual"` / `"union"`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Union => "union",
        }
    }
}

/// Why a merge failed. Every variant is a fail-closed value — no
/// panics, no silent drops.
#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    /// A hint failed validation (bounds / cap / label) — maps to
    /// PF-2008 at the API boundary, which validates first (P2-090);
    /// reaching this inside the engine is a caller bug.
    #[error("invalid hints: {0}")]
    InvalidHints(#[from] HintError),
    /// A validated hint could not be converted to decoded space.
    #[error("hint conversion failed: {0}")]
    HintConversion(#[from] HintMaskError),
    /// The region NMS merge failed.
    #[error("region merge failed: {0}")]
    Nms(#[from] NmsError),
    /// Hints were supplied in `Auto` mode — they would be silently
    /// dropped, so the merge refuses instead.
    #[error("hints are not allowed in auto mode (use manual or union)")]
    HintsInAutoMode,
    /// The two masks are not the same size — a caller bug (both are
    /// built for the same image by construction).
    #[error("mask size mismatch: detection {0}x{1} vs hint {2}x{3}")]
    MaskSizeMismatch(u32, u32, u32, u32),
}

/// The stored-file dims for an upright (decoded) image: swapped
/// exactly when the applied transform is in the 90-degree family
/// (EXIF 5–8) — the swap is the conversion, not a rescale
/// (ADR-0152 §3).
pub fn original_dims(
    decoded_width: u32,
    decoded_height: u32,
    transform: AppliedTransform,
) -> (u32, u32) {
    if transform.swaps_dimensions() {
        (decoded_height, decoded_width)
    } else {
        (decoded_width, decoded_height)
    }
}

/// Merge detections + hints into the reported region list, per mode.
///
/// * `Auto` — the detections, untouched (they were already
///   NMS-merged by the Detect stage); hints must be empty.
/// * `Manual` — the hint regions only, converted original → decoded
///   space; detections are dropped (the caller skips detection).
///   Empty hints give an empty list (an empty mask, never an
///   error).
/// * `Union` — hint regions + detections through [`merge_regions`]
///   at `iou_threshold`: a hint wins any overlap (precedence 0)
///   and the decisions record it. Empty hints give the detections
///   untouched (no re-merge — the Detect stage already merged
///   them).
///
/// Returns the merged regions plus one [`MergeDecision`] per
/// absorbed region (empty unless `Union` merged an overlap).
#[allow(clippy::too_many_arguments)]
pub fn merge_regions_for_mode(
    detections: &[Region],
    hints: &[Hint],
    transform: AppliedTransform,
    orig_width: u32,
    orig_height: u32,
    mode: MergeMode,
    iou_threshold: f32,
) -> Result<(Vec<Region>, Vec<MergeDecision>), MergeError> {
    match mode {
        MergeMode::Auto => {
            if !hints.is_empty() {
                return Err(MergeError::HintsInAutoMode);
            }
            Ok((detections.to_vec(), Vec::new()))
        }
        MergeMode::Manual => {
            let hint_regions = hint_regions(hints, transform, orig_width, orig_height)?;
            Ok((hint_regions, Vec::new()))
        }
        MergeMode::Union => {
            if hints.is_empty() {
                return Ok((detections.to_vec(), Vec::new()));
            }
            let mut all = hint_regions(hints, transform, orig_width, orig_height)?;
            all.extend_from_slice(detections);
            let (merged, decisions) = merge_regions(&all, iou_threshold)?;
            Ok((merged, decisions))
        }
    }
}

/// Validate `hints` against the ORIGINAL dims and convert each to a
/// decoded-space [`Region`] (`kind: Hint`, confidence `1.0` — the
/// user stated it, the model did not guess it — no source model).
fn hint_regions(
    hints: &[Hint],
    transform: AppliedTransform,
    orig_width: u32,
    orig_height: u32,
) -> Result<Vec<Region>, MergeError> {
    validate_hints(hints, orig_width, orig_height)?;
    hints
        .iter()
        .map(|hint| {
            hint_to_region(hint, transform, orig_width, orig_height).map_err(MergeError::from)
        })
        .collect()
}

/// Merge the detection mask and the hint mask into the removal
/// mask, per mode (`255` = remove).
///
/// * `Auto` — the detection mask.
/// * `Manual` — the hint mask.
/// * `Union` — the pixel OR of both.
///
/// Both masks must be the same size; a mismatch is a caller bug.
pub fn merge_masks(
    detection_mask: &GrayImage,
    hint_mask: &GrayImage,
    mode: MergeMode,
) -> Result<GrayImage, MergeError> {
    let (dw, dh) = detection_mask.dimensions();
    let (hw, hh) = hint_mask.dimensions();
    if dw != hw || dh != hh {
        return Err(MergeError::MaskSizeMismatch(dw, dh, hw, hh));
    }
    let mut out = GrayImage::new(dw, dh);
    for (i, px) in out.pixels_mut().enumerate() {
        let d = detection_mask.as_raw()[i];
        let h = hint_mask.as_raw()[i];
        px[0] = match mode {
            MergeMode::Auto => d,
            MergeMode::Manual => h,
            MergeMode::Union => d | h,
        };
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::{RegionKind, RegionShape};

    fn det(x: u32, y: u32, w: u32, h: u32) -> Region {
        Region {
            shape: RegionShape::Box {
                x,
                y,
                width: w,
                height: h,
            },
            kind: RegionKind::Template,
            confidence: 0.9,
            source_model: Some("test-pack".to_string()),
        }
    }

    fn box_hint(x: u32, y: u32, w: u32, h: u32) -> Hint {
        Hint::Box {
            coords: [x, y, w, h],
            label: None,
        }
    }

    fn mask_of(w: u32, h: u32, on: &[(u32, u32)]) -> GrayImage {
        let mut m = GrayImage::new(w, h);
        for &(x, y) in on {
            m.put_pixel(x, y, image::Luma([255]));
        }
        m
    }

    #[test]
    fn mode_serde_roundtrip() {
        for (mode, name) in [
            (MergeMode::Auto, "auto"),
            (MergeMode::Manual, "manual"),
            (MergeMode::Union, "union"),
        ] {
            assert_eq!(mode.name(), name);
            let json = serde_json::to_string(&mode).expect("serializes");
            assert_eq!(json, format!("\"{name}\""));
            let back: MergeMode = serde_json::from_str(&json).expect("deserializes");
            assert_eq!(back, mode);
        }
        assert_eq!(MergeMode::default(), MergeMode::Auto);
        assert!(serde_json::from_str::<MergeMode>("\"sideways\"").is_err());
    }

    #[test]
    fn auto_returns_detections_untouched() {
        let detections = vec![det(1, 1, 4, 4), det(10, 10, 2, 2)];
        let (merged, decisions) = merge_regions_for_mode(
            &detections,
            &[],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Auto,
            0.5,
        )
        .expect("auto merges");
        assert_eq!(merged, detections);
        assert!(decisions.is_empty());
    }

    #[test]
    fn auto_rejects_hints() {
        let err = merge_regions_for_mode(
            &[det(1, 1, 4, 4)],
            &[box_hint(0, 0, 2, 2)],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Auto,
            0.5,
        )
        .expect_err("auto + hints must fail");
        assert!(matches!(err, MergeError::HintsInAutoMode));
    }

    #[test]
    fn manual_returns_hint_regions_only() {
        let detections = vec![det(0, 0, 10, 10)];
        let (merged, decisions) = merge_regions_for_mode(
            &detections,
            &[box_hint(2, 3, 4, 5)],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Manual,
            0.5,
        )
        .expect("manual merges");
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].kind, RegionKind::Hint);
        assert_eq!(merged[0].confidence, 1.0);
        assert_eq!(merged[0].source_model, None);
        assert_eq!(
            merged[0].shape,
            RegionShape::Box {
                x: 2,
                y: 3,
                width: 4,
                height: 5
            }
        );
        assert!(decisions.is_empty());
    }

    #[test]
    fn manual_empty_hints_is_empty_not_an_error() {
        let (merged, _) = merge_regions_for_mode(
            &[det(0, 0, 10, 10)],
            &[],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Manual,
            0.5,
        )
        .expect("manual with no hints merges");
        assert!(merged.is_empty());
    }

    #[test]
    fn manual_rotated_hint_maps_to_decoded_space() {
        // EXIF 6 on a 6x4 original: decoded is 4x6, and the P2-091
        // box (0,0,2,1) maps to decoded x = 3, y = 0..2, w = 1,
        // h = 2 — the same conversion the mask path proves.
        let (merged, _) = merge_regions_for_mode(
            &[],
            &[box_hint(0, 0, 2, 1)],
            AppliedTransform::Rotate90,
            6,
            4,
            MergeMode::Manual,
            0.5,
        )
        .expect("rotated manual merges");
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].shape,
            RegionShape::Box {
                x: 3,
                y: 0,
                width: 1,
                height: 2
            }
        );
    }

    #[test]
    fn union_hint_absorbs_overlapping_detection() {
        // Identical boxes: IoU 1.0, so the hint (precedence 0)
        // wins and the detection is absorbed — one region, kind
        // Hint, decision records the win.
        let (merged, decisions) = merge_regions_for_mode(
            &[det(2, 2, 4, 4)],
            &[box_hint(2, 2, 4, 4)],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Union,
            0.5,
        )
        .expect("union merges");
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].kind, RegionKind::Hint);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].winner_kind, RegionKind::Hint);
        assert_eq!(decisions[0].loser_kind, RegionKind::Template);
    }

    #[test]
    fn union_keeps_disjoint_regions() {
        let (merged, decisions) = merge_regions_for_mode(
            &[det(0, 0, 2, 2)],
            &[box_hint(10, 10, 2, 2)],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Union,
            0.5,
        )
        .expect("union merges");
        assert_eq!(merged.len(), 2);
        assert!(decisions.is_empty());
        assert!(merged.iter().any(|r| r.kind == RegionKind::Hint));
        assert!(merged.iter().any(|r| r.kind == RegionKind::Template));
    }

    #[test]
    fn union_empty_hints_is_detections_untouched() {
        let detections = vec![det(1, 1, 4, 4)];
        let (merged, decisions) = merge_regions_for_mode(
            &detections,
            &[],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Union,
            0.5,
        )
        .expect("union with no hints merges");
        assert_eq!(merged, detections);
        assert!(decisions.is_empty());
    }

    #[test]
    fn union_invalid_hint_fails_closed() {
        // Out of the ORIGINAL dims: a 20x20 stored image, hint
        // past the edge — validation fails before conversion.
        let err = merge_regions_for_mode(
            &[],
            &[box_hint(19, 19, 2, 2)],
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Union,
            0.5,
        )
        .expect_err("out-of-bounds hint must fail");
        assert!(matches!(err, MergeError::InvalidHints(_)));
        // 51 hints fail the cap.
        let many = vec![box_hint(0, 0, 1, 1); 51];
        let err = merge_regions_for_mode(
            &[],
            &many,
            AppliedTransform::Identity,
            20,
            20,
            MergeMode::Union,
            0.5,
        )
        .expect_err("51 hints must fail");
        assert!(matches!(
            err,
            MergeError::InvalidHints(HintError::TooManyHints { got: 51 })
        ));
    }

    #[test]
    fn original_dims_swap_for_the_90_degree_family() {
        for t in [
            AppliedTransform::Rotate90FlipH,
            AppliedTransform::Rotate90,
            AppliedTransform::Rotate270FlipH,
            AppliedTransform::Rotate270,
        ] {
            assert_eq!(original_dims(4, 6, t), (6, 4), "{t:?} swaps");
        }
        for t in [
            AppliedTransform::Identity,
            AppliedTransform::FlipHorizontal,
            AppliedTransform::Rotate180,
            AppliedTransform::FlipVertical,
        ] {
            assert_eq!(original_dims(4, 6, t), (4, 6), "{t:?} keeps");
        }
    }

    #[test]
    fn masks_merge_per_mode() {
        let detection = mask_of(4, 2, &[(0, 0), (1, 0)]);
        let hint = mask_of(4, 2, &[(1, 0), (2, 1)]);
        let auto = merge_masks(&detection, &hint, MergeMode::Auto).expect("auto mask");
        assert_eq!(auto.as_raw(), detection.as_raw());
        let manual = merge_masks(&detection, &hint, MergeMode::Manual).expect("manual mask");
        assert_eq!(manual.as_raw(), hint.as_raw());
        let union = merge_masks(&detection, &hint, MergeMode::Union).expect("union mask");
        assert_eq!(
            union,
            mask_of(4, 2, &[(0, 0), (1, 0), (2, 1)]),
            "union is the pixel OR"
        );
    }

    #[test]
    fn masks_size_mismatch_fails_closed() {
        let detection = mask_of(4, 2, &[]);
        let hint = mask_of(3, 2, &[]);
        let err = merge_masks(&detection, &hint, MergeMode::Union)
            .expect_err("mismatched masks must fail");
        assert!(matches!(err, MergeError::MaskSizeMismatch(4, 2, 3, 2)));
    }
}
