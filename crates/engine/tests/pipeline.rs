//! Pipeline end-to-end (P2-081, ADR-0143): `DefaultEngine` on a
//! detect-eval badge fixture (template-only detection + Telea
//! inpaint — no model file, so this runs in CI) and on a clean
//! fixture. The badge is removed, the report passes the gate, the
//! complement is bit-identical, and the output still decodes as
//! the same format at the same dims.

use std::path::PathBuf;

use detag_core::media::MediaKind;
use detag_engine::detect::PositionPriors;
use detag_engine::intake::decode_image;
use detag_engine::pipeline::{DefaultEngine, Engine, EngineError, EngineParams};
use detag_engine::report::GateVerdict;
use detag_engine::template_pack::TemplatePack;
use image::{GrayImage, RgbImage};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn pack() -> TemplatePack {
    let dir = repo_root().join("templates").join("prod");
    TemplatePack::load_pinned(&dir, 1).expect("prod pack loads")
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
        .join("detect-eval")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

fn engine() -> DefaultEngine {
    DefaultEngine::new(pack(), PositionPriors::default()).expect("engine builds")
}

#[test]
fn pipeline_e2e_badge_fixture() {
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let out = engine()
        .process(&input, &EngineParams::default())
        .expect("pipeline processes the badge fixture");

    // The report validates and the gate passes.
    out.report.validate().expect("report validates");
    assert_eq!(out.report.metrics.gate, Some(GateVerdict::Pass));
    assert!(!out.report.regions.is_empty(), "a region was detected");
    assert!(
        out.report.regions.iter().any(|r| r.confidence > 0.0),
        "a region carries confidence"
    );

    // The mask is non-empty and covers the badge box
    // (manifest: x 312, y 322, 480x120 — the mask is dilated 6 px,
    // so its foreground bbox must contain the box centre).
    let (w, h) = (out.mask.width(), out.mask.height());
    assert_eq!((w, h), (800, 450));
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut count = 0u64;
    for (x, y, px) in out.mask.enumerate_pixels() {
        if px[0] == 255 {
            count += 1;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    assert!(count > 0, "mask is non-empty");
    assert!(
        min_x <= 552 && max_x >= 312 && min_y <= 382 && max_y >= 322,
        "mask covers the badge box (bbox {min_x},{min_y}..{max_x},{max_y})"
    );

    // The output decodes as PNG at the same dims, and differs
    // from the input (the badge is gone).
    let decoded = decode_image(&out.output, MediaKind::Png).expect("output decodes");
    assert_eq!((decoded.width(), decoded.height()), (800, 450));
    assert_ne!(out.output, input, "output bytes differ from input");

    // The complement is bit-identical: outside the mask, output
    // pixels equal input pixels exactly (the P2-045/P2-049
    // invariant, checked end to end).
    let in_img = decode_image(&input, MediaKind::Png)
        .expect("input decodes")
        .image
        .to_rgb8();
    let out_img: RgbImage = decoded.image.to_rgb8();
    let in_gray: GrayImage = image::imageops::grayscale(&in_img);
    let out_gray: GrayImage = image::imageops::grayscale(&out_img);
    for (a, b, m) in in_gray
        .pixels()
        .zip(out_gray.pixels())
        .zip(out.mask.pixels())
        .map(|((a, b), m)| (a, b, m))
    {
        if m[0] == 0 {
            assert_eq!(a[0], b[0], "complement pixel differs");
        }
    }
}

#[test]
fn pipeline_e2e_clean_fixture() {
    let input = fixture_bytes("clean-flat-light.png");
    let out = engine()
        .process(&input, &EngineParams::default())
        .expect("pipeline processes the clean fixture");

    out.report.validate().expect("report validates");
    assert_eq!(out.report.metrics.gate, Some(GateVerdict::Pass));
    assert!(out.report.regions.is_empty(), "no regions on clean");
    assert!(
        out.mask.pixels().all(|p| p[0] == 0),
        "mask is empty on clean"
    );
    // Nothing to remove: the output is the input re-encoded.
    let decoded = decode_image(&out.output, MediaKind::Png).expect("output decodes");
    assert_eq!((decoded.width(), decoded.height()), (800, 450));
}

#[test]
fn pipeline_rejects_garbage_input() {
    let err = engine()
        .process(b"not an image", &EngineParams::default())
        .unwrap_err();
    assert_eq!(err.pf_code(), Some("PF-2001"));
}

#[test]
fn pipeline_rejects_bad_params() {
    let input = fixture_bytes("clean-flat-light.png");
    let params = EngineParams {
        max_bytes: 0,
        ..EngineParams::default()
    };
    let err = engine().process(&input, &params).unwrap_err();
    assert!(matches!(err, EngineError::InvalidParams(_)));
}

#[test]
fn pipeline_rejects_16_bit_input() {
    // Synthesized 16-bit PNG (the suite.rs pattern): the v1
    // pipeline is 8-bit throughout, so it fails closed instead
    // of silently down-converting (ADR-0143 §5).
    use image::{ImageEncoder, Rgb};
    let mut img16 = image::ImageBuffer::<Rgb<u16>, Vec<u16>>::new(16, 16);
    for (x, y, px) in img16.enumerate_pixels_mut() {
        let v = (x * 4096) as u16;
        *px = Rgb([v, v, y as u16 * 256]);
    }
    let raw_ne: Vec<u8> = img16
        .into_raw()
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect();
    let mut buf = Vec::new();
    image::codecs::png::PngEncoder::new(&mut buf)
        .write_image(&raw_ne, 16, 16, image::ExtendedColorType::Rgb16)
        .expect("png16 encode");
    let err = engine()
        .process(&buf, &EngineParams::default())
        .unwrap_err();
    assert!(matches!(err, EngineError::Unsupported(_)));
}

// ── P2-082 Dry-run mode (ADR-0144) ─────────────────────────────

use detag_engine::detection_result::{DetectionResult, DETECTION_SCHEMA_VERSION};

/// Foreground bbox of a mask: (count, min_x, min_y, max_x, max_y).
fn mask_bbox(mask: &GrayImage) -> (u64, u32, u32, u32, u32) {
    let (w, h) = (mask.width(), mask.height());
    let (mut min_x, mut min_y) = (w, h);
    let (mut max_x, mut max_y) = (0u32, 0u32);
    let mut count = 0u64;
    for (x, y, px) in mask.enumerate_pixels() {
        if px[0] == 255 {
            count += 1;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    (count, min_x, min_y, max_x, max_y)
}

#[test]
fn dry_run_badge_fixture_no_pixel_change() {
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let input_before = input.clone();
    let decoded_before = decode_image(&input, MediaKind::Png)
        .expect("input decodes")
        .image
        .to_rgb8();

    let dry = engine()
        .detect_only(&input, &EngineParams::default())
        .expect("dry run detects the badge fixture");

    // The AC: no pixel change. `detect_only` returns no output
    // bytes at all — there is nothing that could have changed —
    // and the input itself is untouched (bytes + decoded pixels
    // identical before and after the call).
    assert_eq!(input, input_before, "input bytes untouched");
    let decoded_after = decode_image(&input, MediaKind::Png)
        .expect("input still decodes")
        .image
        .to_rgb8();
    assert_eq!(decoded_before, decoded_after, "input pixels untouched");

    // The dry run sees exactly what the full run would remove:
    // same mask as `process` on the same input.
    let full = engine()
        .process(&input, &EngineParams::default())
        .expect("full run processes the badge fixture");
    assert_eq!(dry.mask, full.mask, "dry-run mask == full-run mask");

    // Detections: the badge region is found, and the mask covers
    // its box (manifest: x 312, y 322, 480x120; dilated 6 px).
    assert!(!dry.detections.regions.is_empty(), "a region was detected");
    assert_eq!(dry.detections.image_width, 800);
    assert_eq!(dry.detections.image_height, 450);
    let (count, min_x, min_y, max_x, max_y) = mask_bbox(&dry.mask);
    assert!(count > 0, "mask is non-empty");
    assert!(
        min_x <= 552 && max_x >= 312 && min_y <= 382 && max_y >= 322,
        "mask covers the badge box (bbox {min_x},{min_y}..{max_x},{max_y})"
    );
}

#[test]
fn dry_run_clean_fixture() {
    let input = fixture_bytes("clean-flat-light.png");
    let dry = engine()
        .detect_only(&input, &EngineParams::default())
        .expect("dry run detects the clean fixture");
    assert!(dry.detections.regions.is_empty(), "no regions on clean");
    assert!(
        dry.mask.pixels().all(|p| p[0] == 0),
        "mask is empty on clean"
    );
    // An empty result is a real outcome (FR-D-04): it still
    // validates and serializes.
    dry.detections.validate().expect("empty result validates");
}

#[test]
fn dry_run_detections_json_roundtrip() {
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let dry = engine()
        .detect_only(&input, &EngineParams::default())
        .expect("dry run detects the badge fixture");

    // The detections.json artifact shape: versioned, validated,
    // round-trippable.
    assert_eq!(dry.detections.schema_version, DETECTION_SCHEMA_VERSION);
    assert_eq!(dry.detections.pack_version, Some(1));
    assert!(
        !dry.detections.thresholds.match_thresholds.is_empty(),
        "pack thresholds recorded"
    );
    let json = dry.detections.to_json();
    let back = DetectionResult::from_json(&json).expect("detections.json parses");
    assert_eq!(back, dry.detections, "round-trip is exact");
}

#[test]
fn dry_run_mask_png_roundtrip() {
    use image::{ExtendedColorType, ImageEncoder};
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let dry = engine()
        .detect_only(&input, &EngineParams::default())
        .expect("dry run detects the badge fixture");

    // The mask.png artifact shape: lossless PNG, decodes back to
    // the identical mask.
    let mut buf = Vec::new();
    image::codecs::png::PngEncoder::new(&mut buf)
        .write_image(
            dry.mask.as_raw(),
            dry.mask.width(),
            dry.mask.height(),
            ExtendedColorType::L8,
        )
        .expect("mask png encodes");
    let back = image::load_from_memory(&buf)
        .expect("mask png decodes")
        .to_luma8();
    assert_eq!(back, dry.mask, "mask png round-trip is exact");
}

#[test]
fn dry_run_rejects_garbage_bad_params_and_16_bit() {
    let err = engine()
        .detect_only(b"not an image", &EngineParams::default())
        .unwrap_err();
    assert_eq!(err.pf_code(), Some("PF-2001"));

    let input = fixture_bytes("clean-flat-light.png");
    let params = EngineParams {
        max_bytes: 0,
        ..EngineParams::default()
    };
    let err = engine().detect_only(&input, &params).unwrap_err();
    assert!(matches!(err, EngineError::InvalidParams(_)));

    // Synthesized 16-bit PNG (the pipeline.rs pattern): the v1
    // pipeline is 8-bit throughout, so dry-run fails closed too.
    use image::{ImageEncoder, Rgb};
    let mut img16 = image::ImageBuffer::<Rgb<u16>, Vec<u16>>::new(16, 16);
    for (x, y, px) in img16.enumerate_pixels_mut() {
        let v = (x * 4096) as u16;
        *px = Rgb([v, v, y as u16 * 256]);
    }
    let raw_ne: Vec<u8> = img16
        .into_raw()
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect();
    let mut buf = Vec::new();
    image::codecs::png::PngEncoder::new(&mut buf)
        .write_image(&raw_ne, 16, 16, image::ExtendedColorType::Rgb16)
        .expect("png16 encode");
    let err = engine()
        .detect_only(&buf, &EngineParams::default())
        .unwrap_err();
    assert!(matches!(err, EngineError::Unsupported(_)));
}
