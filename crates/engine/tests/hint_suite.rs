//! P2-094 (ADR-0155): hint suite — the assembled hint contract
//! proved from the outside.
//!
//! The unit tests in `hints.rs` (P2-090/091/093) prove each
//! function in isolation and the unit tests in `merge.rs`
//! (P2-092) prove each merge in isolation. This suite proves the
//! assembled contract the pipeline relies on, end to end and
//! independently of those unit tests, through the public
//! `detag_engine::{hints, merge}` API only:
//!
//! * rasterize a hint the way the pipeline does and pin the
//!   golden pixels (box + polygon, identity + rotation);
//! * merge the same hints + detections through BOTH merges and
//!   assert the two agree pixel-for-pixel (the mask merge and
//!   the region merge are built separately — ADR-0153 — so a
//!   drift between them would silently inpaint a different set
//!   than the report lists);
//! * reject the same invalid inputs at every public entry point
//!   (`validate_hints`, `hints_to_mask`,
//!   `merge_regions_for_mode`) with the same error;
//! * run the wire JSON a job body carries through the whole
//!   chain (parse → validate → mask).
//!
//! A rasterizer swap, a merge-mode mix-up, or a validation hole
//! fails here even if a unit test's internal proof were removed.

use detag_engine::hints::{
    hints_to_mask, validate_hints, Hint, HintError, HintMaskError, MAX_HINTS,
};
use detag_engine::merge::{merge_masks, merge_regions_for_mode, MergeError, MergeMode};
use detag_engine::morphology::MorphologyConfig;
use detag_engine::orientation::AppliedTransform;
use detag_engine::pipeline::rasterize_region;
use detag_engine::region::{Region, RegionKind, RegionShape};
use image::GrayImage;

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

/// Render a mask as rows of `#`/`.`, for readable golden
/// failures (the hints.rs unit-test precedent).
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

fn to_gray(mask: &[bool], width: u32, height: u32) -> GrayImage {
    let mut img = GrayImage::new(width, height);
    for (i, &on) in mask.iter().enumerate() {
        if on {
            img.as_mut()[i] = 255;
        }
    }
    img
}

/// Rasterize every region into one row-major mask, through the
/// same public rasterizer the hint path uses.
fn rasterize_all(regions: &[Region], width: u32, height: u32) -> Vec<bool> {
    let mut mask = vec![false; width as usize * height as usize];
    for region in regions {
        rasterize_region(&region.shape, width, height, &mut mask).expect("region rasterizes");
    }
    mask
}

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
fn box_hint_rasterizes_exact_golden_and_policy_dilation() {
    // Box (1,1,2,2) on 8x6 fills exactly its rect — the AC's
    // golden pixels, no dilation.
    let mask = mask_identity(&[box_hint(1, 1, 2, 2)], 8, 6, 0);
    assert_eq!(
        show(&mask, 8),
        ["........", ".##.....", ".##.....", "........", "........", "........",].join("\n")
    );
    // The same box dilated by the policy radius
    // (MorphologyConfig default, 2 px — ADR-0081) grows 2 px in
    // every direction (LInf square), clipped to the image.
    let radius = MorphologyConfig::default().dilate_radius;
    assert_eq!(radius, 2, "the policy radius is 2 px");
    let mask = mask_identity(&[box_hint(1, 1, 2, 2)], 8, 6, radius);
    assert_eq!(
        show(&mask, 8),
        ["#####...", "#####...", "#####...", "#####...", "#####...", "........",].join("\n")
    );
}

#[test]
fn polygon_triangle_rasterizes_golden() {
    // Right triangle (1,1),(5,1),(1,5) on 8x6: the even-odd
    // scanline fill shrinks one pixel per row down the
    // hypotenuse — the same golden the unit tests pin, proved
    // here through the public API.
    let mask = mask_identity(&[poly_hint(&[[1, 1], [5, 1], [1, 5]])], 8, 6, 0);
    assert_eq!(
        show(&mask, 8),
        ["........", "..####..", "..###...", "..##....", "..#.....", "........",].join("\n")
    );
}

#[test]
fn mask_and_region_merges_agree_on_union() {
    // The cross-seam invariant: the Union mask (mask merge) and
    // the Union region list (region merge) cover exactly the
    // same pixels, or the pipeline would inpaint a different set
    // than the report lists.
    let (w, h) = (20, 20);
    // Overlapping: identical boxes — the hint absorbs the
    // detection, one region, kind Hint, decision records it.
    let hints = vec![box_hint(2, 2, 4, 4)];
    let detections = vec![det(2, 2, 4, 4)];
    let hint_mask = mask_identity(&hints, w, h, 0);
    let detection_mask = to_gray(&rasterize_all(&detections, w, h), w, h);
    let union_mask = merge_masks(
        &detection_mask,
        &to_gray(&hint_mask, w, h),
        MergeMode::Union,
    )
    .expect("union mask merges");
    let (merged, decisions) = merge_regions_for_mode(
        &detections,
        &hints,
        AppliedTransform::Identity,
        w,
        h,
        MergeMode::Union,
        0.5,
    )
    .expect("union regions merge");
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].kind, RegionKind::Hint);
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].winner_kind, RegionKind::Hint);
    assert_eq!(decisions[0].loser_kind, RegionKind::Template);
    assert_eq!(
        union_mask.as_raw(),
        to_gray(&rasterize_all(&merged, w, h), w, h).as_raw(),
        "mask merge and region merge cover the same pixels"
    );
    // Disjoint: both survive, and the two merges still agree.
    let hints = vec![box_hint(10, 10, 2, 2)];
    let detections = vec![det(0, 0, 2, 2)];
    let hint_mask = mask_identity(&hints, w, h, 0);
    let detection_mask = to_gray(&rasterize_all(&detections, w, h), w, h);
    let union_mask = merge_masks(
        &detection_mask,
        &to_gray(&hint_mask, w, h),
        MergeMode::Union,
    )
    .expect("union mask merges");
    let (merged, decisions) = merge_regions_for_mode(
        &detections,
        &hints,
        AppliedTransform::Identity,
        w,
        h,
        MergeMode::Union,
        0.5,
    )
    .expect("union regions merge");
    assert_eq!(merged.len(), 2);
    assert!(decisions.is_empty());
    assert_eq!(
        union_mask.as_raw(),
        to_gray(&rasterize_all(&merged, w, h), w, h).as_raw(),
        "mask merge and region merge cover the same pixels (disjoint)"
    );
}

#[test]
fn mode_table_masks_and_regions() {
    // One table for all three modes, masks and regions: Auto is
    // detections only, Manual is hints only, Union is the OR —
    // and Auto + hints is a fail-closed error, never a silent
    // drop.
    let (w, h) = (4, 2);
    let hints = vec![box_hint(1, 0, 1, 1), box_hint(2, 1, 1, 1)];
    let detections = vec![det(0, 0, 2, 1)];
    let hint_mask = to_gray(&mask_identity(&hints, w, h, 0), w, h);
    let detection_mask = to_gray(&rasterize_all(&detections, w, h), w, h);
    let auto = merge_masks(&detection_mask, &hint_mask, MergeMode::Auto).expect("auto mask");
    assert_eq!(auto.as_raw(), detection_mask.as_raw());
    let manual = merge_masks(&detection_mask, &hint_mask, MergeMode::Manual).expect("manual");
    assert_eq!(manual.as_raw(), hint_mask.as_raw());
    let union = merge_masks(&detection_mask, &hint_mask, MergeMode::Union).expect("union");
    let mut expected = vec![0u8; 8];
    expected[0] = 255;
    expected[1] = 255;
    expected[6] = 255;
    assert_eq!(union.as_raw(), &expected, "union is the pixel OR");
    // Regions: Auto returns detections untouched (empty hints),
    // Manual returns hint regions only, Union with empty hints
    // returns detections untouched.
    let (merged, _) = merge_regions_for_mode(
        &detections,
        &[],
        AppliedTransform::Identity,
        w,
        h,
        MergeMode::Auto,
        0.5,
    )
    .expect("auto regions");
    assert_eq!(merged, detections);
    let (merged, _) = merge_regions_for_mode(
        &detections,
        &hints,
        AppliedTransform::Identity,
        w,
        h,
        MergeMode::Manual,
        0.5,
    )
    .expect("manual regions");
    assert_eq!(merged.len(), 2);
    assert!(merged.iter().all(|r| r.kind == RegionKind::Hint));
    let (merged, _) = merge_regions_for_mode(
        &detections,
        &[],
        AppliedTransform::Identity,
        w,
        h,
        MergeMode::Union,
        0.5,
    )
    .expect("union regions");
    assert_eq!(merged, detections);
    // Auto + hints fails closed.
    let err = merge_regions_for_mode(
        &detections,
        &hints,
        AppliedTransform::Identity,
        w,
        h,
        MergeMode::Auto,
        0.5,
    )
    .expect_err("auto + hints must fail");
    assert!(matches!(err, MergeError::HintsInAutoMode));
    // Mismatched masks fail closed.
    let small = GrayImage::new(3, 2);
    let err = merge_masks(&detection_mask, &small, MergeMode::Union)
        .expect_err("mismatched masks must fail");
    assert!(matches!(err, MergeError::MaskSizeMismatch(4, 2, 3, 2)));
}

#[test]
fn invalid_inputs_rejected_at_every_entry() {
    // The same bad input is rejected by validate_hints, by
    // hints_to_mask, and by merge_regions_for_mode — with the
    // same HintError — so no entry point is more lenient than
    // the others.
    let cases: Vec<(Vec<Hint>, HintError)> = vec![
        (
            vec![box_hint(600, 0, 120, 40)],
            HintError::BoxOutOfBounds {
                index: 0,
                x: 600,
                y: 0,
                width: 120,
                height: 40,
                image_width: 640,
                image_height: 480,
            },
        ),
        (
            vec![box_hint(0, 0, 0, 40)],
            HintError::BoxEmpty { index: 0 },
        ),
        (
            vec![poly_hint(&[[10, 20], [30, 40]])],
            HintError::PolygonTooFewPoints { index: 0, got: 2 },
        ),
        (
            vec![poly_hint(&[[10, 20], [640, 20], [130, 60]])],
            HintError::PointOutOfBounds {
                index: 0,
                point_index: 1,
                x: 640,
                y: 20,
                image_width: 640,
                image_height: 480,
            },
        ),
        (
            vec![Hint::Box {
                coords: [0, 0, 10, 10],
                label: Some("x".repeat(129)),
            }],
            HintError::LabelTooLong { index: 0, got: 129 },
        ),
        (
            (0..51).map(|i| box_hint(i, 0, 1, 1)).collect(),
            HintError::TooManyHints { got: 51 },
        ),
    ];
    for (hints, expected) in cases {
        assert_eq!(
            validate_hints(&hints, 640, 480).unwrap_err(),
            expected,
            "validate_hints"
        );
        assert_eq!(
            hints_to_mask(&hints, AppliedTransform::Identity, 640, 480, 640, 480, 0).unwrap_err(),
            HintMaskError::InvalidHints(expected.clone()),
            "hints_to_mask"
        );
        assert!(
            matches!(
                merge_regions_for_mode(
                    &[],
                    &hints,
                    AppliedTransform::Identity,
                    640,
                    480,
                    MergeMode::Union,
                    0.5
                )
                .unwrap_err(),
                MergeError::InvalidHints(ref e) if *e == expected
            ),
            "merge_regions_for_mode rejects {expected:?}"
        );
    }
    assert_eq!(MAX_HINTS, 50, "the cap is 50");
}

#[test]
fn rotated_hint_agrees_across_both_merges() {
    // EXIF 6 (rotate 90° CW) on a 6x4 original: the decoded
    // image is 4x6, and box (0,0,2,1) lands at decoded x = 3,
    // y = 0..2 — through the mask path AND the region path,
    // which must agree pixel-for-pixel.
    let hints = vec![box_hint(0, 0, 2, 1)];
    let mask = hints_to_mask(&hints, AppliedTransform::Rotate90, 6, 4, 4, 6, 0)
        .expect("rotate90 converts");
    assert_eq!(
        show(&mask, 4),
        ["...#", "...#", "....", "....", "....", "...."].join("\n")
    );
    let (merged, _) = merge_regions_for_mode(
        &[],
        &hints,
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
    assert_eq!(
        rasterize_all(&merged, 4, 6),
        mask,
        "region path lands on the same decoded pixels as the mask path"
    );
}

#[test]
fn wire_json_to_mask_chain_and_empty_hints() {
    // The JSON a job body carries parses, validates, and
    // converts to the golden mask — box (1,1,2,2) OR the
    // polygon rect (rows 1-3, cols 2-3) — and an unknown type
    // is rejected by serde before any of it runs.
    let hints: Vec<Hint> = serde_json::from_value(serde_json::json!([
        {"type": "box", "coords": [1, 1, 2, 2], "label": "logo"},
        {"type": "polygon", "coords": [[1, 1], [3, 1], [3, 3], [1, 3]]},
    ]))
    .expect("wire JSON parses");
    assert!(validate_hints(&hints, 8, 6).is_ok());
    let mask = mask_identity(&hints, 8, 6, 0);
    assert_eq!(
        show(&mask, 8),
        ["........", ".###....", ".###....", "..##....", "........", "........",].join("\n")
    );
    let err = serde_json::from_value::<Vec<Hint>>(
        serde_json::json!([{"type": "circle", "coords": [10, 20, 5]}]),
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown variant"));
    // Empty hints: an empty mask — even dilated — and empty
    // regions in Manual, never an error.
    let empty = mask_identity(&[], 4, 4, 2);
    assert!(empty.iter().all(|&p| !p));
    assert_eq!(empty.len(), 16);
    let (merged, _) = merge_regions_for_mode(
        &[det(0, 0, 2, 2)],
        &[],
        AppliedTransform::Identity,
        4,
        4,
        MergeMode::Manual,
        0.5,
    )
    .expect("manual with no hints merges");
    assert!(merged.is_empty());
}
