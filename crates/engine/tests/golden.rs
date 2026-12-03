//! Template golden tests (P2-030, ADR-0094): the detection gate as a
//! test suite, over the P2-026 detection-eval fixture pack (68
//! fixtures: 32 badge + 32 text + 4 clean) with the pinned prod pack
//! (`TemplatePack::load_pinned`, `PF_TEMPLATE_PACK_VERSION`).
//!
//! * Per badge fixture: the OWN template must match at IoU `>= 0.8`
//!   with the manifest box (the P2-030 golden threshold, same as the
//!   `pf-eval` TP definition, ADR-0092). A fixture that fails the bar
//!   fails the suite, named in the failure message.
//! * Clean fixtures: ZERO matches above threshold — any returned
//!   match is a false positive on an image with nothing to detect.
//!
//! Text fixtures are deliberately NOT asserted here: they are
//! negative controls until P2-035 (text detection), and the matcher
//! returns 6 known cross-template matches on them (e.g. `text-ai`
//! on a `text-generated-with-ai` fixture — the ADR-0092 baseline
//! FP 6). Asserting zero FP on text fixtures would fail on the
//! known baseline, not on a regression; the text gate belongs to
//! P2-035. The `pf-eval` baseline (TP 32 / FP 6 / FN 0) stays the
//! record of the text behaviour.
//!
//! The suite guards its own coverage: the badge/clean counts are
//! asserted, so a shrunk manifest cannot silently weaken the gate.
//! Fixture integrity (sha256 + boxes) is the `just
//! eval-fixtures-check` proof, not re-done here.

use std::fs;
use std::path::PathBuf;

use detag_core::config::Settings;
use detag_engine::detect::{match_pack_with_priors, PositionPriors};
use detag_engine::spaces::{Box2, Decoded};
use detag_engine::template_pack::TemplatePack;
use serde::Deserialize;

/// The P2-030 golden threshold: a detection counts at IoU >= 0.8.
const GOLDEN_IOU: f64 = 0.8;

/// `top_k` per template (ADR-0091, same as `pf-calibrate`/`pf-eval`).
const TOP_K: usize = 4;

/// Expected badge fixtures in the pack (P2-026: 8 templates x 4
/// backgrounds x 2 placements, minus the 32 text fixtures).
const EXPECTED_BADGE: usize = 32;

/// Expected clean fixtures in the pack (one per background).
const EXPECTED_CLEAN: usize = 4;

#[derive(Debug, Deserialize)]
struct GoldenManifest {
    detector_id: String,
    pack_version: u32,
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

fn load_fixture(file: &str) -> image::RgbaImage {
    let path = eval_dir().join(file);
    let bytes = fs::read(&path).expect("read fixture");
    image::load_from_memory(&bytes)
        .expect("decode fixture")
        .to_rgba8()
}

/// IoU of a match box (decoded space) against a manifest box.
fn box_iou(a: Box2<Decoded>, b: GoldenBox) -> f64 {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.w);
    let y1 = (a.y + a.height).min(b.y + b.h);
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }
    let inter = u64::from(x1 - x0) * u64::from(y1 - y0);
    let union = u64::from(a.width) * u64::from(a.height) + u64::from(b.w) * u64::from(b.h) - inter;
    inter as f64 / union as f64
}

/// Best own-template IoU on one badge fixture, or `None` when the
/// own template never matched.
fn best_own_iou(
    pack: &TemplatePack,
    fixture: &GoldenFixture,
    priors: &PositionPriors,
) -> Option<f64> {
    let image = load_fixture(&fixture.file);
    let matches = match_pack_with_priors(&image, pack, TOP_K, priors)
        .unwrap_or_else(|e| panic!("match {}: {e}", fixture.file));
    matches
        .iter()
        .filter(|m| m.template == fixture.template)
        .map(|m| box_iou(m.bbox, fixture.bbox))
        .fold(None, |best: Option<f64>, iou| {
            Some(best.map_or(iou, |b: f64| b.max(iou)))
        })
}

#[test]
fn golden_manifest_covers_the_pack() {
    let manifest = load_manifest();
    assert_eq!(manifest.detector_id, "template-pack-prod-1");
    assert_eq!(manifest.pack_version, 1);
    let badge = manifest
        .fixtures
        .iter()
        .filter(|f| f.kind == "badge")
        .count();
    assert_eq!(
        badge, EXPECTED_BADGE,
        "badge fixture count drifted: {badge} vs {EXPECTED_BADGE}"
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
fn badge_fixtures_detect_at_iou_0_8() {
    let manifest = load_manifest();
    let pack = load_pack();
    let priors = PositionPriors::default();
    let badge: Vec<&GoldenFixture> = manifest
        .fixtures
        .iter()
        .filter(|f| f.kind == "badge")
        .collect();
    assert_eq!(
        badge.len(),
        EXPECTED_BADGE,
        "badge fixture count drifted before the gate ran"
    );
    let mut failures: Vec<String> = Vec::new();
    for fixture in badge {
        match best_own_iou(&pack, fixture, &priors) {
            Some(iou) if iou >= GOLDEN_IOU => {}
            Some(iou) => failures.push(format!(
                "{} (template {}): best own-template IoU {:.4} < {:.1}",
                fixture.file, fixture.template, iou, GOLDEN_IOU
            )),
            None => failures.push(format!(
                "{} (template {}): own template never matched",
                fixture.file, fixture.template
            )),
        }
    }
    assert!(
        failures.is_empty(),
        "golden gate failed on {} badge fixture(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn clean_fixtures_have_zero_matches() {
    let manifest = load_manifest();
    let pack = load_pack();
    let priors = PositionPriors::default();
    assert_eq!(
        manifest.clean.len(),
        EXPECTED_CLEAN,
        "clean fixture count drifted before the gate ran"
    );
    let mut failures: Vec<String> = Vec::new();
    for clean in &manifest.clean {
        let image = load_fixture(&clean.file);
        let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
            .unwrap_or_else(|e| panic!("match {}: {e}", clean.file));
        if !matches.is_empty() {
            let found: Vec<String> = matches
                .iter()
                .map(|m| format!("{}@{:.3}", m.template, m.score))
                .collect();
            failures.push(format!(
                "{}: {} false positive(s): {}",
                clean.file,
                matches.len(),
                found.join(", ")
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "golden gate failed on {} clean fixture(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}
