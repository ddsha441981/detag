//! Text-model golden tests (P2-042, ADR-0105): the text-detection
//! gate as a test suite, over the P2-026 detection-eval fixture pack
//! (68 fixtures: 32 badge + 32 text + 4 clean), running the real
//! PP-OCRv5 DBNet detector (`DbNetDetector`, default
//! `TextDetConfig`) through the P2-033 `OrtRuntime`.
//!
//! Yardstick (owner decision 2026-12-07, ADR-0105 option B + D):
//! IoU is measured against the TIGHT glyph box — the template PNG's
//! alpha bbox offset by the fixture placement — at `>= 0.5`, NOT
//! against the manifest box at 0.6. The manifest box is the template
//! PLACEMENT box (transparent padding included): a perfect detector
//! returning the exact glyph box scores only ~0.34 against it (e.g.
//! `text-ai-generated`: tight glyphs 409x43 inside a 640x80 placement
//! box), so the 0.6 manifest-box gate could only pass by gaming it.
//! The 0.5 bar is set by the detector's box geometry, not by the
//! kit's guessed 0.6: DBNet returns the glyph CORE (x-height band,
//! shorter than the full ascender-to-descender extent) widened by the
//! unclip, so tight-box IoU straddles 0.6 (26/32 pass 0.6, 5
//! near-miss at 0.54–0.57) and 31/32 pass 0.5 (min non-miss 0.539).
//!
//! Known limit (ADR-0105 option D, owner decision 2026-12-07): the
//! gate runs on 31 of the 32 text fixtures. `text-ai-noise-blocks-
//! corner.png` — the 2-letter "AI" mark (tight 57x47, font 64) on
//! the busy noise-blocks background at corner placement — is NOT
//! detected (the detector returns only a 3x2 speck); the mark is
//! human-legible and its centre twin detects fine (tight-IoU 0.72),
//! so this is a real detector limitation, not a fixture defect. It
//! is excluded from the gate HERE, by name, with exactly one
//! exclusion asserted — never silently — and recorded in README.md
//! (Known limitations) and for the P2-044 model cards.
//!
//! * Per gated text fixture: at least one returned region must
//!   overlap the tight glyph box at IoU `>= 0.5`. A fixture that
//!   fails the bar fails the suite, named in the failure message.
//! * Clean fixtures: at most ONE returned region, and it must be
//!   low-confidence (score `< LOW_CONFIDENCE`, ADR-0105 §3) — a
//!   clean image has nothing to detect, so any confident box is a
//!   false positive the suite must catch.
//!
//! The real-model run is env-gated (the P2-035 precedent): it runs
//! only when `PF_ENGINE_MODELS_DIR` points at a dir holding the
//! model file (the worker boot downloads it there; CI has no model
//! file, so the run skips there). The manifest pin is always
//! checked by `textdet.rs::manifest_entry_is_pinned`; the suite
//! guards its own coverage (text/clean counts asserted), so a
//! shrunk manifest cannot silently weaken the gate. Fixture
//! integrity (sha256 + boxes) is the `just eval-fixtures-check`
//! proof, not re-done here.

use std::fs;
use std::path::PathBuf;

use detag_core::config::Settings;
use detag_engine::ort_runtime::{OrtConfig, OrtRuntime};
use detag_engine::region::{Region, RegionShape};
use detag_engine::template_pack::TemplatePack;
use detag_engine::textdet::{DbNetDetector, TextDetConfig, TextDetector};
use image::{RgbImage, RgbaImage};
use serde::Deserialize;

/// The P2-042 golden threshold (ADR-0105, owner decision B):
/// a text detection counts at tight-box IoU >= 0.5.
const GOLDEN_IOU: f64 = 0.5;

/// A "low-confidence" region (ADR-0105 §3): a clean-fixture FP is
/// tolerated only below this score.
const LOW_CONFIDENCE: f32 = 0.9;

/// Expected text fixtures in the pack (P2-026: 4 text templates x
/// 4 backgrounds x 2 placements).
const EXPECTED_TEXT: usize = 32;

/// Text fixtures the gate actually runs on (ADR-0105, owner
/// decision D): 32 minus the one documented known-limit miss.
const EXPECTED_GATED: usize = 31;

/// The one known-limit fixture, excluded from the gate by name
/// (ADR-0105, owner decision D): the 2-letter "AI" mark on the
/// busy noise-blocks background at corner placement is not
/// detected by the real DBNet detector. The suite asserts exactly
/// one fixture is excluded, so the exclusion cannot silently grow
/// or dangle if the fixture is renamed.
const KNOWN_LIMIT_FIXTURE: &str = "text-ai-noise-blocks-corner.png";

/// Expected clean fixtures in the pack (one per background).
const EXPECTED_CLEAN: usize = 4;

#[derive(Debug, Deserialize)]
struct GoldenManifest {
    fixtures: Vec<GoldenFixture>,
    clean: Vec<GoldenClean>,
}

#[derive(Debug, Deserialize)]
struct GoldenFixture {
    file: String,
    template: String,
    kind: String,
    #[serde(rename = "box")]
    bbox: GoldenBox,
    scale: f64,
}

#[derive(Debug, Deserialize, Clone, Copy)]
struct GoldenBox {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Debug, Deserialize)]
struct GoldenClean {
    file: String,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn eval_dir() -> PathBuf {
    repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
        .join("detect-eval")
}

fn load_pack() -> TemplatePack {
    let settings = Settings::load().expect("load settings");
    let pack_dir = repo_root().join("templates").join("prod");
    TemplatePack::load_pinned(&pack_dir, settings.template_pack_version)
        .expect("load pinned prod pack")
}

fn load_manifest() -> GoldenManifest {
    let text = fs::read_to_string(eval_dir().join("manifest.json")).expect("read eval manifest");
    serde_json::from_str(&text).expect("parse eval manifest")
}

fn load_fixture(file: &str) -> RgbImage {
    let path = eval_dir().join(file);
    let bytes = fs::read(&path).expect("read fixture");
    image::load_from_memory(&bytes)
        .expect("decode fixture")
        .to_rgb8()
}

/// Build the real DBNet detector when the model file is present;
/// `None` (skip) when `PF_ENGINE_MODELS_DIR` is unset or the model
/// file is absent — the P2-035 env-gate (CI has no model file).
fn real_detector() -> Option<DbNetDetector> {
    let models_dir = match std::env::var("PF_ENGINE_MODELS_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => {
            eprintln!("SKIP: PF_ENGINE_MODELS_DIR not set (no model file in CI)");
            return None;
        }
    };
    let model_path = models_dir.join("PP-OCRv5_mobile_det_infer.onnx");
    if !model_path.is_file() {
        eprintln!("SKIP: model file absent at {}", model_path.display());
        return None;
    }
    let config = OrtConfig {
        threads: 2,
        arena: true,
        gpu: false,
        pool_size: 1,
    };
    let runtime = OrtRuntime::new(config, &model_path).expect("runtime must init");
    Some(DbNetDetector::new(runtime, TextDetConfig::default()).expect("detector must build"))
}

/// The tight glyph box of a template: the bbox of its visible
/// (alpha > 0) pixels. A template with no visible pixel is a pack
/// defect — fail closed rather than returning an empty box.
fn alpha_bbox(image: &RgbaImage) -> GoldenBox {
    let (width, height) = image.dimensions();
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for (x, y, pixel) in image.enumerate_pixels() {
        if pixel[3] > 0 {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    assert!(
        max_x >= min_x && max_y >= min_y,
        "template has no visible (alpha > 0) pixel"
    );
    GoldenBox {
        x: min_x,
        y: min_y,
        w: max_x - min_x + 1,
        h: max_y - min_y + 1,
    }
}

/// The tight glyph box of one fixture: the template's alpha bbox
/// offset by the fixture placement. The fixture box IS the template
/// at scale 1.0 (placement box == template size); any other scale
/// fails closed here so the derivation is revisited, not silently
/// wrong.
fn tight_box(fixture: &GoldenFixture, pack: &TemplatePack) -> GoldenBox {
    assert_eq!(
        fixture.scale, 1.0,
        "fixture {} has scale {}, tight-box derivation assumes 1.0",
        fixture.file, fixture.scale
    );
    let template = pack
        .get(&fixture.template)
        .unwrap_or_else(|| panic!("template {} not in pack", fixture.template));
    assert_eq!(
        (template.width, template.height),
        (fixture.bbox.w, fixture.bbox.h),
        "fixture {} box {:?} != template {} size {}x{}",
        fixture.file,
        fixture.bbox,
        fixture.template,
        template.width,
        template.height
    );
    let alpha = alpha_bbox(&template.image);
    GoldenBox {
        x: fixture.bbox.x + alpha.x,
        y: fixture.bbox.y + alpha.y,
        w: alpha.w,
        h: alpha.h,
    }
}

/// IoU of a detected region box against a manifest box.
fn region_iou(region: &Region, b: GoldenBox) -> f64 {
    let (x, y, w, h) = match region.shape {
        RegionShape::Box {
            x,
            y,
            width,
            height,
        } => (x, y, width, height),
        _ => return 0.0,
    };
    let x0 = x.max(b.x);
    let y0 = y.max(b.y);
    let x1 = (x + w).min(b.x + b.w);
    let y1 = (y + h).min(b.y + b.h);
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }
    let inter = u64::from(x1 - x0) * u64::from(y1 - y0);
    let union = u64::from(w) * u64::from(h) + u64::from(b.w) * u64::from(b.h) - inter;
    inter as f64 / union as f64
}

/// Best IoU over all returned regions on one fixture, or `None`
/// when the detector returned nothing.
fn best_iou(regions: &[Region], bbox: GoldenBox) -> Option<f64> {
    regions
        .iter()
        .map(|r| region_iou(r, bbox))
        .fold(None, |best: Option<f64>, iou| {
            Some(best.map_or(iou, |b: f64| b.max(iou)))
        })
}

#[test]
fn textdet_manifest_covers_the_pack() {
    let manifest = load_manifest();
    let text = manifest
        .fixtures
        .iter()
        .filter(|f| f.kind == "text")
        .count();
    assert_eq!(
        text, EXPECTED_TEXT,
        "text fixture count drifted: {text} vs {EXPECTED_TEXT}"
    );
    assert_eq!(
        manifest.clean.len(),
        EXPECTED_CLEAN,
        "clean fixture count drifted: {} vs {EXPECTED_CLEAN}",
        manifest.clean.len()
    );
    assert_eq!(manifest.fixtures.len(), 64, "marked fixture count drifted");
}

#[test]
fn text_fixtures_detect_at_tight_iou_0_5() {
    let Some(detector) = real_detector() else {
        return;
    };
    let pack = load_pack();
    let manifest = load_manifest();
    let text: Vec<&GoldenFixture> = manifest
        .fixtures
        .iter()
        .filter(|f| f.kind == "text")
        .collect();
    assert_eq!(
        text.len(),
        EXPECTED_TEXT,
        "text fixture count drifted before the gate ran"
    );
    let mut failures: Vec<String> = Vec::new();
    let mut gated = 0usize;
    let mut skipped = 0usize;
    for fixture in text {
        if fixture.file == KNOWN_LIMIT_FIXTURE {
            skipped += 1;
            eprintln!(
                "{}: SKIPPED — documented known limit (ADR-0105 D): \
                 2-letter 'AI' on noise-blocks corner is not detected",
                fixture.file
            );
            continue;
        }
        gated += 1;
        let tight = tight_box(fixture, &pack);
        let image = load_fixture(&fixture.file);
        let regions = detector
            .detect(&image)
            .unwrap_or_else(|e| panic!("detect {}: {e}", fixture.file));
        match best_iou(&regions, tight) {
            Some(iou) if iou >= GOLDEN_IOU => {
                eprintln!(
                    "{}: best tight-box IoU {:.4} ({} region(s))",
                    fixture.file,
                    iou,
                    regions.len()
                );
            }
            Some(iou) => failures.push(format!(
                "{}: best tight-box IoU {:.4} < {:.1} ({} region(s): {:?})",
                fixture.file,
                iou,
                GOLDEN_IOU,
                regions.len(),
                regions
                    .iter()
                    .map(|r| (r.shape.clone(), r.confidence))
                    .collect::<Vec<_>>()
            )),
            None => failures.push(format!("{}: detector returned no regions", fixture.file)),
        }
    }
    assert_eq!(
        skipped, 1,
        "known-limit exclusion drifted: {skipped} fixture(s) named {KNOWN_LIMIT_FIXTURE}"
    );
    assert_eq!(
        gated, EXPECTED_GATED,
        "gated fixture count drifted: {gated} vs {EXPECTED_GATED}"
    );
    assert!(
        failures.is_empty(),
        "golden gate failed on {} text fixture(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn clean_fixtures_have_at_most_one_low_confidence_fp() {
    let Some(detector) = real_detector() else {
        return;
    };
    let manifest = load_manifest();
    assert_eq!(
        manifest.clean.len(),
        EXPECTED_CLEAN,
        "clean fixture count drifted before the gate ran"
    );
    let mut failures: Vec<String> = Vec::new();
    for clean in &manifest.clean {
        let image = load_fixture(&clean.file);
        let regions = detector
            .detect(&image)
            .unwrap_or_else(|e| panic!("detect {}: {e}", clean.file));
        eprintln!(
            "{}: {} region(s): {:?}",
            clean.file,
            regions.len(),
            regions
                .iter()
                .map(|r| (r.shape.clone(), r.confidence))
                .collect::<Vec<_>>()
        );
        if regions.len() > 1 {
            failures.push(format!(
                "{}: {} regions (at most 1 tolerated): {:?}",
                clean.file,
                regions.len(),
                regions
                    .iter()
                    .map(|r| (r.shape.clone(), r.confidence))
                    .collect::<Vec<_>>()
            ));
        } else if let Some(region) = regions.first() {
            if region.confidence >= LOW_CONFIDENCE {
                failures.push(format!(
                    "{}: single region is confident ({:.4} >= {:.2}), not a low-confidence FP: {:?}",
                    clean.file, region.confidence, LOW_CONFIDENCE, region.shape
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "golden gate failed on {} clean fixture(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
