//! Pipeline end-to-end (P2-081, ADR-0143): `DefaultEngine` on a
//! detect-eval badge fixture (template-only detection + Telea
//! inpaint — no model file, so this runs in CI) and on a clean
//! fixture. The badge is removed, the report passes the gate, the
//! complement is bit-identical, and the output still decodes as
//! the same format at the same dims.

use std::path::PathBuf;

use detag_core::media::MediaKind;
use detag_engine::detect::PositionPriors;
use detag_engine::encode::scan_metadata_presence;
use detag_engine::hints::Hint;
use detag_engine::intake::decode_image;
use detag_engine::merge::MergeMode;
use detag_engine::pipeline::{DefaultEngine, Engine, EngineError, EngineParams};
use detag_engine::region::RegionKind;
use detag_engine::report::{GateVerdict, ENGINE_VERSION};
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
fn dry_run_and_report_carry_version_stamps() {
    // P2-087: every report carries its engine + model versions —
    // the dry-run detections, and the full run's quality report.
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let dry = engine()
        .detect_only(&input, &EngineParams::default())
        .expect("dry run detects the badge fixture");
    assert_eq!(dry.detections.engine_version, ENGINE_VERSION);
    assert_eq!(dry.detections.engine_version, "engine-0.1.0");
    // Template-only engine: no text detector ran, so no model
    // version entry is invented — absence means "unknown".
    assert!(
        dry.detections.model_versions.is_empty(),
        "template-only run carries no model_versions entries, got {:?}",
        dry.detections.model_versions
    );
    assert_eq!(dry.detections.pack_version, Some(1));
    // The template region's provenance is the pack's canonical
    // detector_id (same string the batch stamps).
    assert!(
        dry.detections
            .regions
            .iter()
            .any(|r| r.source_model.as_deref() == Some("template-pack-prod-1")),
        "a template region carries source_model template-pack-prod-1"
    );

    let full = engine()
        .process(&input, &EngineParams::default())
        .expect("full run processes the badge fixture");
    assert_eq!(full.report.engine_version, ENGINE_VERSION);
    assert_eq!(
        full.report.models.template_pack.as_deref(),
        Some("template-pack-prod-1"),
        "the quality report stamps the pack that produced it"
    );
    full.report.validate().expect("stamped report validates");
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
fn manual_mode_inpaints_only_the_hint() {
    // P2-092 (FR-D-03): Manual = hints only. On the clean
    // fixture (no detections) the mask is exactly the hint box
    // grown by the policy radius (2 px, ADR-0081) — NOT the
    // 6 px inpaint band — and the report carries one Hint
    // region, confidence 1.0.
    let input = fixture_bytes("clean-flat-light.png");
    let params = EngineParams {
        mode: MergeMode::Manual,
        hints: vec![Hint::Box {
            coords: [10, 10, 20, 20],
            label: None,
        }],
        ..EngineParams::default()
    };
    let out = engine()
        .process(&input, &params)
        .expect("manual run processes the clean fixture");
    let (count, min_x, min_y, max_x, max_y) = mask_bbox(&out.mask);
    assert_eq!(
        (count, min_x, min_y, max_x, max_y),
        (576, 8, 8, 31, 31),
        "manual mask is the hint box + 2 px policy dilation"
    );
    assert_eq!(out.report.regions.len(), 1, "one hint region");
    assert_eq!(out.report.regions[0].kind, RegionKind::Hint);
    assert_eq!(out.report.regions[0].confidence, 1.0);
    out.report.validate().expect("manual report validates");
    assert_eq!(
        out.report.metrics.gate,
        Some(GateVerdict::Pass),
        "flat hint area inpaints cleanly"
    );
}

#[test]
fn detect_only_manual_returns_hint_regions() {
    // P2-092: the dry run follows the same merge — Manual
    // returns the hint as a Hint region and the hint mask.
    let input = fixture_bytes("clean-flat-light.png");
    let params = EngineParams {
        mode: MergeMode::Manual,
        hints: vec![Hint::Box {
            coords: [10, 10, 20, 20],
            label: None,
        }],
        ..EngineParams::default()
    };
    let dry = engine()
        .detect_only(&input, &params)
        .expect("manual dry run processes the clean fixture");
    assert_eq!(dry.detections.regions.len(), 1, "one hint region");
    assert_eq!(dry.detections.regions[0].kind, RegionKind::Hint);
    dry.detections.validate().expect("hint result validates");
    let (count, min_x, min_y, max_x, max_y) = mask_bbox(&dry.mask);
    assert_eq!(
        (count, min_x, min_y, max_x, max_y),
        (576, 8, 8, 31, 31),
        "manual dry-run mask is the hint box + 2 px"
    );
}

#[test]
fn auto_mode_rejects_hints() {
    // P2-092: Auto = detections only — hints would be silently
    // dropped, so the engine fails closed instead.
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let params = EngineParams {
        mode: MergeMode::Auto,
        hints: vec![Hint::Box {
            coords: [10, 10, 20, 20],
            label: None,
        }],
        ..EngineParams::default()
    };
    let err = engine()
        .process(&input, &params)
        .expect_err("auto + hints must fail");
    assert!(
        matches!(err, EngineError::Plan(_)),
        "auto + hints fails at the plan stage, got {err:?}"
    );
    assert!(
        err.to_string().contains("auto mode"),
        "error names the mode rule, got {err}"
    );
}

#[test]
fn union_mode_merges_hint_with_detection() {
    // P2-092 (FR-D-03): Union = hints + detections, hint
    // precedence. The hint covers the badge's manifest box
    // exactly (x 312, y 322, 480x120), so it absorbs that
    // detection: same region count, one Hint region, and the
    // union mask is a superset of the auto mask.
    let input = fixture_bytes("badge-ai-generated-flat-light-corner.png");
    let auto_dry = engine()
        .detect_only(&input, &EngineParams::default())
        .expect("auto dry run detects the badge fixture");
    let n = auto_dry.detections.regions.len();
    assert!(n >= 1, "a region was detected");

    let params = EngineParams {
        mode: MergeMode::Union,
        hints: vec![Hint::Box {
            coords: [312, 322, 480, 120],
            label: Some("badge".to_string()),
        }],
        ..EngineParams::default()
    };
    let union_dry = engine()
        .detect_only(&input, &params)
        .expect("union dry run processes the badge fixture");
    assert_eq!(
        union_dry.detections.regions.len(),
        n,
        "hint absorbed the detection it overlaps, nothing duplicated"
    );
    assert_eq!(
        union_dry
            .detections
            .regions
            .iter()
            .filter(|r| r.kind == RegionKind::Hint)
            .count(),
        1,
        "exactly one Hint region, got {:?}",
        union_dry.detections.regions
    );
    for (a, u) in auto_dry.mask.pixels().zip(union_dry.mask.pixels()) {
        assert!(u[0] >= a[0], "union mask is a superset of the auto mask");
    }

    let full = engine()
        .process(&input, &params)
        .expect("union run processes the badge fixture");
    assert!(
        full.report
            .regions
            .iter()
            .any(|r| r.kind == RegionKind::Hint),
        "union report carries the Hint region"
    );
    full.report.validate().expect("union report validates");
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

// P2-083 (ADR-0145): metadata_only mode — byte-level EXIF/XMP
// strip, C2PA preserved, pixels bit-exact (FR-D-09, NFR-43).

fn image_fixture(name: &str) -> Vec<u8> {
    let path = repo_root().join("fixtures").join("images").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

fn video_fixture(name: &str) -> Vec<u8> {
    let path = repo_root().join("fixtures").join("videos").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

fn tiff_fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("icc")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

/// Minimal valid TIFF header as an EXIF payload (empty IFD).
fn exif_tiff_payload() -> Vec<u8> {
    let mut v = b"Exif\0\0".to_vec();
    v.extend_from_slice(b"II*\0\x08\0\0\0\x00\x00");
    v
}

fn xmp_jpeg_payload() -> Vec<u8> {
    let mut v = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    v.extend_from_slice(b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"></x:xmpmeta>");
    v
}

/// Fake JUMBF APP11 payload: "JP" + instance + sequence + a
/// dummy `jumb` box (presence is structural — APP11/JP — not
/// a manifest parse; full c2pa-rs verification is P6-001).
fn jumbf_app11_payload() -> Vec<u8> {
    let mut v = b"JP".to_vec();
    v.extend_from_slice(&1u16.to_be_bytes()); // box instance
    v.extend_from_slice(&1u32.to_be_bytes()); // packet sequence
    v.extend_from_slice(b"\0\0\0\x10jumbFAKEJUMBFDATA");
    v
}

/// Insert a JPEG segment right after SOI.
fn insert_jpeg_segment(jpeg: &[u8], marker: u8, payload: &[u8]) -> Vec<u8> {
    assert_eq!(&jpeg[..2], b"\xFF\xD8", "input is a JPEG");
    let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
    out.extend_from_slice(&jpeg[..2]);
    out.push(0xFF);
    out.push(marker);
    out.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&jpeg[2..]);
    out
}

/// PNG CRC-32 (IEEE, reflected) — chunk CRCs must verify or
/// the container is corrupt.
fn png_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Insert a PNG chunk before IEND.
fn insert_png_chunk(png: &[u8], chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "input is a PNG");
    let iend = png
        .windows(4)
        .position(|w| w == b"IEND")
        .expect("IEND present")
        - 4;
    let mut chunk = Vec::with_capacity(data.len() + 12);
    chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
    chunk.extend_from_slice(chunk_type);
    chunk.extend_from_slice(data);
    let mut crc_data = Vec::with_capacity(4 + data.len());
    crc_data.extend_from_slice(chunk_type);
    crc_data.extend_from_slice(data);
    chunk.extend_from_slice(&png_crc32(&crc_data).to_be_bytes());
    let mut out = Vec::with_capacity(png.len() + chunk.len());
    out.extend_from_slice(&png[..iend]);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&png[iend..]);
    out
}

/// XMP as a PNG iTXt chunk: keyword + compression flag (0) +
/// method (0) + empty language + empty translated keyword + text.
fn xmp_png_itxt_data() -> Vec<u8> {
    let mut v = b"XML:com.adobe.xmp\0".to_vec();
    v.push(0);
    v.push(0);
    v.push(0); // empty language tag
    v.push(0); // empty translated keyword
    v.extend_from_slice(b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"></x:xmpmeta>");
    v
}

/// Fake C2PA `caBX` payload (chunk-type presence is the
/// structural check; the JUMBF content is not parsed here).
fn cabx_payload() -> Vec<u8> {
    b"\0\0\0\x10jumbFAKEC2PADATA".to_vec()
}

/// Append a WebP chunk at the end (after the image chunk —
/// the standard trailing position for metadata chunks) and
/// fix the RIFF size.
fn append_webp_chunk(webp: &[u8], fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    assert_eq!(&webp[..4], b"RIFF", "input is a RIFF");
    assert_eq!(&webp[8..12], b"WEBP", "input is a WebP");
    let mut out = webp.to_vec();
    out.extend_from_slice(fourcc);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    let size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    out
}

#[test]
fn metadata_only_jpeg_strips_exif_xmp_preserves_c2pa_pixels_bitexact() {
    let clean = image_fixture("img-512-jpg-badge.jpg");
    let mut input = insert_jpeg_segment(&clean, 0xE1, &exif_tiff_payload());
    input = insert_jpeg_segment(&input, 0xE1, &xmp_jpeg_payload());
    let jumbf = jumbf_app11_payload();
    input = insert_jpeg_segment(&input, 0xEB, &jumbf);
    let input_before = input.clone();
    let decoded_before = decode_image(&input, MediaKind::Jpeg)
        .expect("input decodes")
        .image
        .to_rgb8();

    let out = engine()
        .metadata_only(&input, &EngineParams::default())
        .expect("metadata_only runs on the JPEG fixture");

    // The AC: pixels bit-exact — the compressed payload is
    // copied, never re-encoded.
    assert_eq!(input, input_before, "input bytes untouched");
    let decoded_after = decode_image(&out.output, MediaKind::Jpeg)
        .expect("output decodes")
        .image
        .to_rgb8();
    assert_eq!(decoded_before, decoded_after, "pixels bit-exact");
    assert_eq!(out.kind, MediaKind::Jpeg);

    // EXIF + XMP gone (container scan proves it), C2PA kept.
    let presence = scan_metadata_presence(&out.output, MediaKind::Jpeg).expect("output scans");
    assert!(!presence.exif, "EXIF stripped");
    assert!(!presence.xmp, "XMP stripped");
    assert!(out.c2pa_present, "C2PA present in the output");
    assert!(
        out.output
            .windows(jumbf.len())
            .any(|w| w == jumbf.as_slice()),
        "APP11 JUMBF bytes preserved verbatim"
    );
    assert_eq!(out.exif_removed, 1);
    assert_eq!(out.xmp_removed, 1);
    assert!(
        out.output.len() < input.len(),
        "output is shorter by the dropped segments"
    );
}

#[test]
fn metadata_only_png_strips_exif_xmp_preserves_cabx_pixels_bitexact() {
    let clean = image_fixture("img-512-png-badge.png");
    let exif_payload = exif_tiff_payload()[6..].to_vec(); // raw TIFF, no "Exif\0\0"
    let mut input = insert_png_chunk(&clean, b"eXIf", &exif_payload);
    input = insert_png_chunk(&input, b"iTXt", &xmp_png_itxt_data());
    let cabx = cabx_payload();
    input = insert_png_chunk(&input, b"caBX", &cabx);
    let decoded_before = decode_image(&input, MediaKind::Png)
        .expect("input decodes")
        .image
        .to_rgb8();

    let out = engine()
        .metadata_only(&input, &EngineParams::default())
        .expect("metadata_only runs on the PNG fixture");

    let decoded_after = decode_image(&out.output, MediaKind::Png)
        .expect("output decodes")
        .image
        .to_rgb8();
    assert_eq!(decoded_before, decoded_after, "pixels bit-exact");
    assert_eq!(out.kind, MediaKind::Png);
    let presence = scan_metadata_presence(&out.output, MediaKind::Png).expect("output scans");
    assert!(!presence.exif, "EXIF stripped");
    assert!(!presence.xmp, "XMP stripped");
    assert!(out.c2pa_present, "C2PA present in the output");
    assert!(
        out.output.windows(cabx.len()).any(|w| w == cabx.as_slice()),
        "caBX bytes preserved verbatim"
    );
    assert_eq!(out.exif_removed, 1);
    assert_eq!(out.xmp_removed, 1);
}

#[test]
fn metadata_only_webp_strips_exif_xmp_preserves_c2pa_pixels_bitexact() {
    let clean = image_fixture("img-512-webp-badge.webp");
    let exif_payload = exif_tiff_payload()[6..].to_vec(); // raw TIFF, no "Exif\0\0"
    let mut input = append_webp_chunk(&clean, b"EXIF", &exif_payload);
    input = append_webp_chunk(
        &input,
        b"XMP ",
        b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"></x:xmpmeta>",
    );
    let c2pa = b"\0\0\0\x10jumbFAKEC2PAWEBP".to_vec();
    input = append_webp_chunk(&input, b"C2PA", &c2pa);
    let decoded_before = decode_image(&input, MediaKind::WebP)
        .expect("input decodes")
        .image
        .to_rgb8();

    let out = engine()
        .metadata_only(&input, &EngineParams::default())
        .expect("metadata_only runs on the WebP fixture");

    let decoded_after = decode_image(&out.output, MediaKind::WebP)
        .expect("output decodes")
        .image
        .to_rgb8();
    assert_eq!(decoded_before, decoded_after, "pixels bit-exact");
    assert_eq!(out.kind, MediaKind::WebP);
    let presence = scan_metadata_presence(&out.output, MediaKind::WebP).expect("output scans");
    assert!(!presence.exif, "EXIF stripped");
    assert!(!presence.xmp, "XMP stripped");
    assert!(out.c2pa_present, "C2PA present in the output");
    assert!(
        out.output.windows(c2pa.len()).any(|w| w == c2pa.as_slice()),
        "C2PA chunk bytes preserved verbatim"
    );
    assert_eq!(out.exif_removed, 1);
    assert_eq!(out.xmp_removed, 1);
}

#[test]
fn metadata_only_clean_fixture_is_byte_identical() {
    for (name, kind) in [
        ("img-512-png-clean.png", MediaKind::Png),
        ("img-512-jpg-clean.jpg", MediaKind::Jpeg),
        ("img-512-webp-clean.webp", MediaKind::WebP),
    ] {
        let input = image_fixture(name);
        let out = engine()
            .metadata_only(&input, &EngineParams::default())
            .unwrap_or_else(|e| panic!("metadata_only on clean {name}: {e}"));
        assert_eq!(
            out.output, input,
            "nothing to strip: pure stream copy ({name})"
        );
        assert_eq!(out.kind, kind);
        assert_eq!(out.exif_removed, 0);
        assert_eq!(out.xmp_removed, 0);
        assert!(!out.c2pa_present, "no C2PA in a clean fixture ({name})");
    }
}

#[test]
fn metadata_only_accepts_16bit_png_pixels_bitexact() {
    // Unlike `process` (8-bit pipeline), metadata_only never
    // touches pixels, so a 16-bit source is accepted — the
    // surgery is byte-level (ADR-0145 §4).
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
    let before = decode_image(&buf, MediaKind::Png)
        .expect("16-bit input decodes")
        .image;
    let out = engine()
        .metadata_only(&buf, &EngineParams::default())
        .expect("metadata_only accepts a 16-bit PNG");
    let after = decode_image(&out.output, MediaKind::Png)
        .expect("output decodes")
        .image;
    assert_eq!(before.as_bytes(), after.as_bytes(), "pixels bit-exact");
}

#[test]
fn metadata_only_rejects_garbage_bad_params_video_and_tiff() {
    let err = engine()
        .metadata_only(b"not an image", &EngineParams::default())
        .unwrap_err();
    assert_eq!(err.pf_code(), Some("PF-2001"));

    let input = fixture_bytes("clean-flat-light.png");
    let params = EngineParams {
        max_bytes: 0,
        ..EngineParams::default()
    };
    let err = engine().metadata_only(&input, &params).unwrap_err();
    assert!(matches!(err, EngineError::InvalidParams(_)));

    // Video: true stream copy is Phase 3 (ffmpeg); the v1
    // engine fails closed at intake (NotAnImage).
    let video = video_fixture("vid-720p-10s-clean.mp4");
    let err = engine()
        .metadata_only(&video, &EngineParams::default())
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Intake(_)),
        "video fails closed at intake, got {err:?}"
    );

    // TIFF: no byte-surgery path in this ticket (IFD rewrite
    // is a follow-up); the engine fails closed, never silently
    // re-encodes.
    let tiff = tiff_fixture("tiff-srgb.tiff");
    let err = engine()
        .metadata_only(&tiff, &EngineParams::default())
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Unsupported(_)),
        "TIFF fails closed as unsupported, got {err:?}"
    );
}
