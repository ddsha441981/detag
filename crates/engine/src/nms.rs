//! Non-max suppression + region merge (P2-015, FR-D-04, FR-D-06,
//! ADR-0083).
//!
//! Detectors (E2.3) and user hints (FR-D-03) all produce [`Region`]s,
//! and the same watermark is routinely detected twice — a template
//! match and a text hit on the same badge, or a hint overlapping a
//! detection the user already drew. This module collapses those
//! duplicates into one region per watermark BEFORE any mask work
//! (P2-016 tiles, P2-049 paste-back), so downstream never inpaints
//! the same pixels twice.
//!
//! # Rules (ADR-0083 pins them)
//!
//! * Overlap is bounding-box IoU. For a box or polygon the box is
//!   [`Region::bbox`]; for an RLE mask it is the TIGHT box of the
//!   foreground pixels (decoded via [`crate::rle::decode_rle`]) —
//!   the loose full-mask rect `bbox()` returns would merge masks
//!   whose ink never touches.
//! * Precedence: [`RegionKind::Hint`] beats `Template` beats `Text`.
//!   Inside one kind the higher confidence wins; then the larger
//!   area; then the lower input index. The order is total, so the
//!   merge is deterministic for identical input + threshold
//!   (FR-D-06).
//! * A region whose IoU with an already-kept region is `>=
//!   threshold` (and `> 0.0` — disjoint regions never merge, even
//!   at threshold `0.0`) is MERGED into that kept region, not just
//!   dropped: the kept region's shape becomes the union box, the
//!   loser's provenance is absorbed, and the decision is logged in
//!   the returned [`MergeDecision`]s. The winner's kind, confidence
//!   and `source_model` are unchanged — a hint that absorbs a
//!   template detection stays a hint at confidence `1.0`.
//! * The merged shape is the union bbox ONLY when it actually grows
//!   coverage: if the loser's bbox is already inside the winner's,
//!   the winner's shape is kept byte-for-byte (a polygon stays a
//!   polygon). The union box is a conservative superset — the
//!   merged region always covers every pixel both regions covered,
//!   so inpainting can never under-cover a watermark.
//! * The default threshold is [`NMS_IOU_THRESHOLD`] (`0.5`, chosen
//!   here — the kit never numbers it; see ADR-0083), exposed as
//!   `PF_NMS_IOU_THRESHOLD` in core config, `0.0..=1.0`.
//!
//! # What this does NOT do
//!
//! No caller yet: detectors land in E2.3 and the mask suite (P2-019)
//! re-proves the invariants — the parse-only precedent (P2-003–
//! P2-014). No pixel work: IoU is computed on boxes, never on
//! decoded pixels (except the RLE tight-box scan, which is a
//! foreground-extent scan, not a mask op).

use crate::region::{BoundingBox, Region, RegionError, RegionKind, RegionSet, RegionShape};
use crate::rle::RleError;

/// Default IoU threshold for overlap merging (ADR-0083): two
/// regions whose bbox IoU is `>= 0.5` are the same watermark.
/// The classic NMS default — half the union area shared — and the
/// smallest value at which a same-size detection shifted by half
/// its side (IoU `1/3`) still counts as a separate detection.
pub const NMS_IOU_THRESHOLD: f32 = 0.5;

/// Why a merge failed. No panics: every rejection is a value.
#[derive(Debug, thiserror::Error)]
pub enum NmsError {
    /// The threshold is not a finite number in `0.0..=1.0`.
    #[error("invalid NMS IoU threshold {0}: must be finite and in 0.0..=1.0")]
    InvalidThreshold(f32),
    /// An RLE mask could not be decoded while tightening its bbox.
    #[error("rle mask failed to decode: {0}")]
    InvalidRuns(#[from] RleError),
    /// The input set failed validation.
    #[error("invalid region set: {0}")]
    InvalidSet(#[from] RegionError),
}

/// One merge decision, logged for every absorbed region so a
/// `detect_only` response can say exactly what merged into what
/// (FR-D-04 — the detection JSON carries the decisions).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct MergeDecision {
    /// Position of the surviving region in the merged output.
    pub kept: usize,
    /// Input index of the region that was absorbed.
    pub merged: usize,
    /// The bbox IoU that triggered the merge (`>= threshold`).
    pub iou: f64,
    /// Kind of the surviving (winning) region.
    pub winner_kind: RegionKind,
    /// Kind of the absorbed region.
    pub loser_kind: RegionKind,
}

/// Precedence rank of a region kind: lower wins. A user hint
/// (FR-D-03) always beats any automatic detection, and a
/// deterministic template match beats a text-detector guess.
pub fn precedence(kind: RegionKind) -> u8 {
    match kind {
        RegionKind::Hint => 0,
        RegionKind::Template => 1,
        RegionKind::Text => 2,
    }
}

/// Intersection-over-union of two bounding boxes: `|A ∩ B| /
/// |A ∪ B|`. `0.0` when they do not touch, `1.0` when identical.
/// `u64` math throughout — no overflow at the 8000-px cap.
pub fn iou(a: &BoundingBox, b: &BoundingBox) -> f64 {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x as u64 + u64::from(a.width)).min(b.x as u64 + u64::from(b.width));
    let bottom = (a.y as u64 + u64::from(a.height)).min(b.y as u64 + u64::from(b.height));
    if right <= left as u64 || bottom <= top as u64 {
        return 0.0;
    }
    let inter = (right - left as u64) * (bottom - top as u64);
    let union = a.area() + b.area() - inter;
    if union == 0 {
        return 0.0;
    }
    inter as f64 / union as f64
}

/// The tight bounding box of a shape: the box itself, the
/// polygon's min/max vertex box, or — for an RLE mask — the
/// smallest box containing every foreground pixel (decoded from
/// the runs). `None` when the shape has no box at all (an empty
/// polygon, or an all-background mask).
pub fn tight_bbox(shape: &RegionShape) -> Result<Option<BoundingBox>, NmsError> {
    match shape {
        RegionShape::RleMask {
            width,
            height,
            runs,
        } => {
            let mask = crate::rle::decode_rle(runs, *width, *height)?;
            let mut min_x = u32::MAX;
            let mut min_y = u32::MAX;
            let mut max_x = 0u32;
            let mut max_y = 0u32;
            let mut any = false;
            for (i, fg) in mask.iter().enumerate() {
                if !fg {
                    continue;
                }
                any = true;
                let x = (i as u32) % *width;
                let y = (i as u32) / *width;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            if !any {
                return Ok(None);
            }
            Ok(Some(BoundingBox {
                x: min_x,
                y: min_y,
                width: max_x - min_x + 1,
                height: max_y - min_y + 1,
            }))
        }
        other => Ok(other.bbox()),
    }
}

/// IoU of two regions over their tight bboxes. `0.0` when either
/// region has no box (empty polygon / all-background mask).
pub fn region_iou(a: &Region, b: &Region) -> Result<f64, NmsError> {
    match (tight_bbox(&a.shape)?, tight_bbox(&b.shape)?) {
        (Some(box_a), Some(box_b)) => Ok(iou(&box_a, &box_b)),
        _ => Ok(0.0),
    }
}

/// Smallest box containing both boxes.
fn union_bbox(a: &BoundingBox, b: &BoundingBox) -> BoundingBox {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x as u64 + u64::from(a.width)).max(b.x as u64 + u64::from(b.width));
    let bottom = (a.y as u64 + u64::from(a.height)).max(b.y as u64 + u64::from(b.height));
    BoundingBox {
        x,
        y,
        width: (right - u64::from(x)) as u32,
        height: (bottom - u64::from(y)) as u32,
    }
}

/// Whether `inner`'s box lies fully inside `outer`'s box.
fn bbox_contains(outer: &BoundingBox, inner: &BoundingBox) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && u64::from(inner.x) + u64::from(inner.width)
            <= u64::from(outer.x) + u64::from(outer.width)
        && u64::from(inner.y) + u64::from(inner.height)
            <= u64::from(outer.y) + u64::from(outer.height)
}

/// Merge overlapping regions (see the module docs for the rules).
/// Returns the merged regions in precedence order — winner first —
/// plus one [`MergeDecision`] per absorbed region, in merge order.
/// The input order is preserved only through the deterministic
/// tie-break (lower input index first); the output is sorted by
/// the precedence order, not by input order.
pub fn merge_regions(
    regions: &[Region],
    iou_threshold: f32,
) -> Result<(Vec<Region>, Vec<MergeDecision>), NmsError> {
    if !iou_threshold.is_finite() || !(0.0..=1.0).contains(&iou_threshold) {
        return Err(NmsError::InvalidThreshold(iou_threshold));
    }
    let threshold = f64::from(iou_threshold);

    // Total deterministic order: precedence, then confidence desc,
    // then area desc, then input index asc (FR-D-06 — the same
    // input + threshold always merges the same way).
    let mut order: Vec<usize> = (0..regions.len()).collect();
    order.sort_by(|&a, &b| {
        let ra = &regions[a];
        let rb = &regions[b];
        precedence(ra.kind)
            .cmp(&precedence(rb.kind))
            .then_with(|| rb.confidence.total_cmp(&ra.confidence))
            .then_with(|| rb.area().cmp(&ra.area()))
            .then_with(|| a.cmp(&b))
    });

    // Tight bboxes up front: each region's box is computed once,
    // and a kept region's box is re-derived from its (possibly
    // grown) shape on every comparison below.
    let mut boxes: Vec<Option<BoundingBox>> = Vec::with_capacity(regions.len());
    for region in regions {
        boxes.push(tight_bbox(&region.shape)?);
    }

    let mut kept: Vec<Region> = Vec::new();
    let mut decisions: Vec<MergeDecision> = Vec::new();
    for &idx in &order {
        let region = &regions[idx];
        let Some(region_box) = boxes[idx] else {
            // No box (empty polygon / all-background mask): it can
            // never overlap anything, so it is kept as-is.
            kept.push(region.clone());
            continue;
        };
        // Best overlapping kept region wins the merge: highest IoU,
        // ties to the lowest kept position (deterministic).
        let mut best: Option<(usize, f64)> = None;
        for (kept_pos, kept_region) in kept.iter().enumerate() {
            let Some(kept_box) = tight_bbox(&kept_region.shape)? else {
                continue;
            };
            let overlap = iou(&region_box, &kept_box);
            if overlap > 0.0 && overlap >= threshold {
                let better = match best {
                    Some((_, best_iou)) => overlap > best_iou,
                    None => true,
                };
                if better {
                    best = Some((kept_pos, overlap));
                }
            }
        }
        match best {
            Some((kept_pos, overlap)) => {
                let winner = &mut kept[kept_pos];
                let winner_kind = winner.kind;
                // Grow the winner's shape only when the loser
                // sticks out: a contained loser leaves the winner
                // byte-for-byte (a polygon stays a polygon).
                let winner_box = tight_bbox(&winner.shape)?.expect("kept region has a box");
                if !bbox_contains(&winner_box, &region_box) {
                    let grown = union_bbox(&winner_box, &region_box);
                    winner.shape = RegionShape::Box {
                        x: grown.x,
                        y: grown.y,
                        width: grown.width,
                        height: grown.height,
                    };
                }
                decisions.push(MergeDecision {
                    kept: kept_pos,
                    merged: idx,
                    iou: overlap,
                    winner_kind,
                    loser_kind: region.kind,
                });
            }
            None => kept.push(region.clone()),
        }
    }
    Ok((kept, decisions))
}

/// Merge a whole [`RegionSet`]: validates it first (fail-closed),
/// then merges with [`merge_regions`], preserving the schema
/// version and image dims.
pub fn merge_region_set(
    set: &RegionSet,
    iou_threshold: f32,
) -> Result<(RegionSet, Vec<MergeDecision>), NmsError> {
    set.validate()?;
    let (regions, decisions) = merge_regions(&set.regions, iou_threshold)?;
    Ok((
        RegionSet {
            schema_version: set.schema_version,
            image_width: set.image_width,
            image_height: set.image_height,
            regions,
        },
        decisions,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::{Point, RegionSet};

    fn box_region(x: u32, y: u32, w: u32, h: u32, kind: RegionKind, confidence: f32) -> Region {
        Region {
            shape: RegionShape::Box {
                x,
                y,
                width: w,
                height: h,
            },
            kind,
            confidence,
            source_model: Some("test-model".to_string()),
        }
    }

    fn hint(x: u32, y: u32, w: u32, h: u32) -> Region {
        Region {
            shape: RegionShape::Box {
                x,
                y,
                width: w,
                height: h,
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        }
    }

    fn rle_region(runs: Vec<u32>, kind: RegionKind, confidence: f32) -> Region {
        Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 2,
                runs,
            },
            kind,
            confidence,
            source_model: None,
        }
    }

    #[test]
    fn iou_identical_is_one_disjoint_is_zero() {
        let a = BoundingBox {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        assert_eq!(iou(&a, &a), 1.0);
        let b = BoundingBox {
            x: 20,
            y: 0,
            width: 10,
            height: 10,
        };
        assert_eq!(iou(&a, &b), 0.0);
        // Edge-touching boxes share no pixels.
        let c = BoundingBox {
            x: 10,
            y: 0,
            width: 10,
            height: 10,
        };
        assert_eq!(iou(&a, &c), 0.0);
    }

    #[test]
    fn iou_half_overlap_is_one_third() {
        // Same-size squares shifted by half a side: inter 50,
        // union 150.
        let a = BoundingBox {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let b = BoundingBox {
            x: 5,
            y: 0,
            width: 10,
            height: 10,
        };
        assert!((iou(&a, &b) - 1.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn iou_contained_box_is_half() {
        // A 10x2 (area 20) containing a 5x2 (area 10): inter 10,
        // union 20 -> 0.5 exactly.
        let a = BoundingBox {
            x: 0,
            y: 0,
            width: 10,
            height: 2,
        };
        let b = BoundingBox {
            x: 0,
            y: 0,
            width: 5,
            height: 2,
        };
        assert_eq!(iou(&a, &b), 0.5);
    }

    #[test]
    fn iou_zero_area_box_is_zero() {
        // Degenerate input never panics and never claims overlap.
        let a = BoundingBox {
            x: 0,
            y: 0,
            width: 0,
            height: 10,
        };
        let b = BoundingBox {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        assert_eq!(iou(&a, &b), 0.0);
    }

    #[test]
    fn empty_input_merges_to_empty() {
        let (kept, decisions) = merge_regions(&[], 0.5).expect("empty merges");
        assert!(kept.is_empty());
        assert!(decisions.is_empty());
    }

    #[test]
    fn disjoint_regions_all_kept() {
        let regions = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(20, 0, 10, 10, RegionKind::Text, 0.8),
            box_region(0, 20, 10, 10, RegionKind::Template, 0.7),
        ];
        let (kept, decisions) = merge_regions(&regions, 0.5).expect("disjoint merges");
        assert_eq!(kept.len(), 3);
        assert!(decisions.is_empty());
    }

    #[test]
    fn hint_wins_over_template_despite_lower_confidence() {
        // THE AC: user hints win precedence. The hint carries 0.5
        // confidence against a 0.99 template detection on the same
        // box — the hint still wins and the template is absorbed.
        let regions = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.99),
            Region {
                shape: RegionShape::Box {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                },
                kind: RegionKind::Hint,
                confidence: 0.5,
                source_model: None,
            },
        ];
        let (kept, decisions) = merge_regions(&regions, 0.5).expect("hint merges");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].kind, RegionKind::Hint);
        assert_eq!(kept[0].confidence, 0.5);
        assert_eq!(kept[0].source_model, None);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].kept, 0);
        assert_eq!(decisions[0].merged, 0);
        assert_eq!(decisions[0].iou, 1.0);
        assert_eq!(decisions[0].winner_kind, RegionKind::Hint);
        assert_eq!(decisions[0].loser_kind, RegionKind::Template);
    }

    #[test]
    fn template_beats_text_and_higher_confidence_wins_within_kind() {
        let regions = vec![
            box_region(0, 0, 10, 10, RegionKind::Text, 0.99),
            box_region(0, 0, 10, 10, RegionKind::Template, 0.6),
            box_region(30, 30, 10, 10, RegionKind::Text, 0.5),
            box_region(30, 30, 10, 10, RegionKind::Text, 0.9),
        ];
        let (kept, decisions) = merge_regions(&regions, 0.5).expect("precedence merges");
        assert_eq!(kept.len(), 2);
        // First kept region: the template (beats the 0.99 text).
        assert_eq!(kept[0].kind, RegionKind::Template);
        assert_eq!(kept[0].confidence, 0.6);
        // Second: the 0.9 text (beats the 0.5 text of the same kind).
        assert_eq!(kept[1].kind, RegionKind::Text);
        assert_eq!(kept[1].confidence, 0.9);
        assert_eq!(decisions.len(), 2);
    }

    #[test]
    fn threshold_boundary_merges_at_and_keeps_below() {
        // IoU exactly 0.5 (the contained-box case above).
        let regions = vec![
            box_region(0, 0, 10, 2, RegionKind::Template, 0.9),
            box_region(0, 0, 5, 2, RegionKind::Text, 0.8),
        ];
        let (kept, _) = merge_regions(&regions, 0.5).expect("boundary merges");
        assert_eq!(kept.len(), 1);
        let (kept, _) = merge_regions(&regions, 0.6).expect("boundary keeps");
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn threshold_zero_merges_overlap_but_never_disjoint() {
        let overlapping = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(9, 9, 10, 10, RegionKind::Text, 0.8),
        ];
        let (kept, decisions) = merge_regions(&overlapping, 0.0).expect("zero merges overlap");
        assert_eq!(kept.len(), 1);
        assert_eq!(decisions.len(), 1);
        assert!(decisions[0].iou > 0.0);
        let disjoint = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(20, 20, 10, 10, RegionKind::Text, 0.8),
        ];
        let (kept, decisions) = merge_regions(&disjoint, 0.0).expect("zero keeps disjoint");
        assert_eq!(kept.len(), 2);
        assert!(decisions.is_empty());
    }

    #[test]
    fn threshold_one_only_merges_identical_boxes() {
        let identical = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(0, 0, 10, 10, RegionKind::Text, 0.8),
        ];
        let (kept, _) = merge_regions(&identical, 1.0).expect("one merges identical");
        assert_eq!(kept.len(), 1);
        let shifted = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(1, 0, 10, 10, RegionKind::Text, 0.8),
        ];
        let (kept, _) = merge_regions(&shifted, 1.0).expect("one keeps shifted");
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn invalid_threshold_rejected() {
        let regions = vec![box_region(0, 0, 10, 10, RegionKind::Template, 0.9)];
        for bad in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
            assert!(
                matches!(
                    merge_regions(&regions, bad),
                    Err(NmsError::InvalidThreshold(_))
                ),
                "threshold {bad} must be rejected"
            );
        }
        for good in [0.0, 0.5, 1.0] {
            merge_regions(&regions, good).expect("boundary threshold is valid");
        }
    }

    #[test]
    fn merged_shape_is_union_box_and_winner_provenance_kept() {
        // Two overlapping templates: inter 8x10=80, union 120 ->
        // IoU 2/3 >= 0.5, so they merge; the winner grows to the
        // union box (0,0,12,10) and keeps ITS confidence + model.
        let regions = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(2, 0, 10, 10, RegionKind::Template, 0.8),
        ];
        let (kept, decisions) = merge_regions(&regions, 0.5).expect("union merges");
        assert_eq!(kept.len(), 1);
        assert_eq!(
            kept[0].shape,
            RegionShape::Box {
                x: 0,
                y: 0,
                width: 12,
                height: 10
            }
        );
        assert_eq!(kept[0].confidence, 0.9);
        assert_eq!(kept[0].source_model.as_deref(), Some("test-model"));
        assert_eq!(decisions.len(), 1);
        assert!((decisions[0].iou - 2.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn rle_tight_bbox_keeps_non_touching_masks_separate() {
        // Both masks cover the full 4x2 rect, but their INK never
        // touches: mask 1 is the right half, mask 2 the left half
        // of row 0 only. The loose full-rect bbox would claim IoU
        // 1.0; the tight boxes are disjoint, so both survive.
        let regions = vec![
            rle_region(vec![2, 2, 2, 2], RegionKind::Template, 0.9),
            rle_region(vec![0, 2, 6], RegionKind::Text, 0.8),
        ];
        let (kept, decisions) = merge_regions(&regions, 0.5).expect("rle merges");
        assert_eq!(kept.len(), 2);
        assert!(decisions.is_empty());
        // And the tight boxes themselves:
        assert_eq!(
            tight_bbox(&regions[0].shape).expect("tight box"),
            Some(BoundingBox {
                x: 2,
                y: 0,
                width: 2,
                height: 2
            })
        );
        assert_eq!(
            tight_bbox(&regions[1].shape).expect("tight box"),
            Some(BoundingBox {
                x: 0,
                y: 0,
                width: 2,
                height: 1
            })
        );
    }

    #[test]
    fn rle_all_background_mask_never_merges() {
        let regions = vec![
            rle_region(vec![8], RegionKind::Template, 0.9),
            box_region(0, 0, 4, 2, RegionKind::Text, 0.8),
        ];
        let (kept, decisions) = merge_regions(&regions, 0.5).expect("bg mask merges");
        assert_eq!(kept.len(), 2);
        assert!(decisions.is_empty());
        assert_eq!(tight_bbox(&regions[0].shape).expect("tight box"), None);
    }

    #[test]
    fn contained_loser_keeps_winner_shape() {
        // A polygon winner fully contains the loser's box: the
        // winner stays a polygon — the merge absorbs the loser
        // without rewriting the winner's geometry. The loser is
        // 8x8 inside the polygon's 11x11 bbox (IoU 64/121 ≈ 0.53),
        // so it clears the 0.5 threshold.
        let winner = Region {
            shape: RegionShape::Polygon {
                points: vec![
                    Point { x: 0, y: 0 },
                    Point { x: 10, y: 0 },
                    Point { x: 10, y: 10 },
                    Point { x: 0, y: 10 },
                ],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        };
        let loser = box_region(1, 1, 8, 8, RegionKind::Text, 0.9);
        let regions = vec![loser, winner.clone()];
        let (kept, decisions) = merge_regions(&regions, 0.5).expect("contained merges");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].shape, winner.shape);
        assert_eq!(decisions.len(), 1);
    }

    #[test]
    fn merge_region_set_preserves_schema_and_dims() {
        let set = RegionSet::new(
            100,
            80,
            vec![
                hint(0, 0, 10, 10),
                box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
                box_region(50, 50, 5, 5, RegionKind::Text, 0.7),
            ],
        );
        let (merged, decisions) = merge_region_set(&set, 0.5).expect("set merges");
        assert_eq!(merged.schema_version, 1);
        assert_eq!(merged.image_width, 100);
        assert_eq!(merged.image_height, 80);
        assert_eq!(merged.regions.len(), 2);
        assert_eq!(decisions.len(), 1);
        merged.validate().expect("merged set validates");
    }

    #[test]
    fn merge_region_set_rejects_invalid_set() {
        let mut set = RegionSet::new(100, 80, vec![]);
        set.schema_version = 2;
        assert!(matches!(
            merge_region_set(&set, 0.5),
            Err(NmsError::InvalidSet(_))
        ));
    }

    #[test]
    fn merge_decisions_roundtrip_json() {
        let regions = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(0, 0, 10, 10, RegionKind::Text, 0.8),
        ];
        let (_, decisions) = merge_regions(&regions, 0.5).expect("decisions merge");
        let json = serde_json::to_string(&decisions[0]).expect("decision serializes");
        assert_eq!(
            json,
            r#"{"kept":0,"merged":1,"iou":1.0,"winner_kind":"template","loser_kind":"text"}"#
        );
        let back: MergeDecision = serde_json::from_str(&json).expect("decision parses");
        assert_eq!(back, decisions[0]);
    }

    #[test]
    fn merge_is_deterministic_for_same_input() {
        let regions = vec![
            box_region(0, 0, 10, 10, RegionKind::Template, 0.9),
            box_region(5, 0, 10, 10, RegionKind::Text, 0.85),
            box_region(8, 0, 10, 10, RegionKind::Template, 0.8),
            box_region(40, 40, 5, 5, RegionKind::Hint, 1.0),
            box_region(41, 41, 5, 5, RegionKind::Text, 0.7),
        ];
        let first = merge_regions(&regions, 0.5).expect("first merge");
        let second = merge_regions(&regions, 0.5).expect("second merge");
        assert_eq!(first, second);
    }

    /// Seeded xorshift64 — the P2-012/P2-014 property-test shape
    /// (no `rand` in the workspace; deterministic by construction).
    fn xorshift64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    #[test]
    fn property_merge_invariants_1000_cases() {
        let mut state = 0x9E3779B97F4A7C15u64;
        for _ in 0..1000 {
            let n = 1 + (xorshift64(&mut state) % 6) as usize;
            let mut regions = Vec::with_capacity(n);
            for _ in 0..n {
                let x = (xorshift64(&mut state) % 90) as u32;
                let y = (xorshift64(&mut state) % 70) as u32;
                let w = 1 + (xorshift64(&mut state) % 20) as u32;
                let h = 1 + (xorshift64(&mut state) % 20) as u32;
                let kind = match xorshift64(&mut state) % 3 {
                    0 => RegionKind::Hint,
                    1 => RegionKind::Template,
                    _ => RegionKind::Text,
                };
                let confidence = (xorshift64(&mut state) % 101) as f32 / 100.0;
                regions.push(box_region(x, y, w, h, kind, confidence));
            }
            let threshold = (xorshift64(&mut state) % 101) as f32 / 100.0;
            let (kept, decisions) =
                merge_regions(&regions, threshold).expect("random merge never fails");
            // Never more regions than the input; one decision per
            // absorbed region.
            assert!(kept.len() <= regions.len());
            assert_eq!(decisions.len(), regions.len() - kept.len());
            // Every decision was triggered by a real overlap at or
            // above the threshold.
            for d in &decisions {
                assert!(d.iou > 0.0 && d.iou >= f64::from(threshold));
            }
            // Coverage: every input bbox is contained in some kept
            // bbox (merges only grow boxes, never shrink them).
            for region in &regions {
                let rb = region.bbox().expect("box region has a box");
                assert!(
                    kept.iter().any(|k| {
                        let kb = k.bbox().expect("kept box has a box");
                        bbox_contains(&kb, &rb)
                    }),
                    "input box {rb:?} is not covered by any kept region"
                );
            }
            // Determinism: the same input merges the same way twice.
            let again = merge_regions(&regions, threshold).expect("re-merge never fails");
            assert_eq!((kept, decisions), again);
        }
    }
}
