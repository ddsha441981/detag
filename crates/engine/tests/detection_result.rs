//! Detection result schema snapshots (P2-038, ADR-0101): the
//! `DetectionResult` JSON, pinned with insta — a changed snapshot
//! is reviewed like a code change (see
//! `05-QUALITY/01-test-strategy.md`, "Snapshot testing").
//!
//! What is snapshotted here:
//! * `detection_result_badge_match` — a REAL matcher run: the
//!   first badge fixture of the P2-026 pack, matched with the
//!   pinned prod pack (`match_pack_with_priors`, top_k 4, default
//!   priors), every returned match converted to a `Region`
//!   (kind `template`, confidence = the raw NCC score,
//!   `source_model` = the pack's `detector_id`). The test asserts
//!   the own template matched at IoU >= 0.8 first, so the snapshot
//!   pins a real detection, not an arbitrary list.
//! * `detection_result_clean_empty` — the first clean fixture:
//!   zero matches, empty regions — the empty result is a real
//!   outcome (FR-D-04), not an error.
//! * `detection_result_full_options` — hand-built: every optional
//!   field populated (text + overlay thresholds, all three stage
//!   timings, one text region) with `pack_version` absent, so the
//!   snapshot pins the optional-field serialization (skipped
//!   `None`s, always-present empty maps).
//!
//! What is FIXED, not measured: the timings (`match_ms` 100 /
//! `total_ms` 100) are fixture values so the snapshots are
//! deterministic — production measures them (see
//! `DetectionTimings`). Everything else in snapshots 1–2 is the
//! real matcher output; `model_versions` is empty there because no
//! ONNX model ran (the matcher is pure NCC) — and the PP-OCRv5
//! model reports no version anyway (ADR-0098), so no entry is
//! invented. Snapshot 3's model map stays empty for the same
//! reason; the non-empty map shape is pinned by the exact-JSON
//! unit test in `detection_result.rs`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use detag_core::config::Settings;
use detag_engine::detect::{match_pack_with_priors, PositionPriors};
use detag_engine::detection_result::{DetectionResult, DetectionThresholds, DetectionTimings};
use detag_engine::region::{Region, RegionKind, RegionShape};
use detag_engine::spaces::{Box2, Decoded};
use detag_engine::template_pack::TemplatePack;
use serde::Deserialize;

/// `top_k` per template (ADR-0091, same as `pf-calibrate`/`pf-eval`).
const TOP_K: usize = 4;

/// The P2-030 golden threshold: a detection counts at IoU >= 0.8.
const GOLDEN_IOU: f64 = 0.8;

/// Fixed fixture timings (ms) so the snapshots are deterministic.
/// Production measures these; see `DetectionTimings`.
const FIXTURE_MATCH_MS: u64 = 100;
const FIXTURE_TOTAL_MS: u64 = 100;

#[derive(Debug, Deserialize)]
struct EvalManifest {
    fixtures: Vec<EvalFixture>,
    clean: Vec<EvalClean>,
}

#[derive(Debug, Deserialize)]
struct EvalFixture {
    file: String,
    template: String,
    kind: String,
    #[serde(rename = "box")]
    bbox: EvalBox,
}

#[derive(Debug, Deserialize, Clone, Copy)]
struct EvalBox {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Debug, Deserialize)]
struct EvalClean {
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

fn load_manifest() -> EvalManifest {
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
fn box_iou(a: Box2<Decoded>, b: EvalBox) -> f64 {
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

/// The per-template match thresholds that governed the run, taken
/// from the pack manifest itself (no invented values).
fn match_thresholds(pack: &TemplatePack) -> BTreeMap<String, f32> {
    pack.templates
        .iter()
        .map(|t| (t.name.clone(), t.params.match_threshold))
        .collect()
}

fn fixture_timings() -> DetectionTimings {
    DetectionTimings {
        match_ms: Some(FIXTURE_MATCH_MS),
        text_detect_ms: None,
        overlay_ms: None,
        total_ms: FIXTURE_TOTAL_MS,
    }
}

/// Convert matcher output to regions: kind `template`, confidence
/// = the raw measured NCC score, `source_model` = the pack's
/// `detector_id` (`template-pack-prod-1`).
fn regions_from_matches(
    pack: &TemplatePack,
    matches: &[detag_engine::detect::Match],
) -> Vec<Region> {
    matches
        .iter()
        .map(|m| Region {
            shape: RegionShape::Box {
                x: m.bbox.x,
                y: m.bbox.y,
                width: m.bbox.width,
                height: m.bbox.height,
            },
            kind: RegionKind::Template,
            confidence: m.score,
            source_model: Some(pack.detector_id()),
        })
        .collect()
}

#[test]
fn detection_result_badge_match() {
    let manifest = load_manifest();
    let pack = load_pack();
    let priors = PositionPriors::default();
    let fixture = manifest
        .fixtures
        .iter()
        .find(|f| f.kind == "badge")
        .expect("pack has a badge fixture");
    let image = load_fixture(&fixture.file);
    let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
        .unwrap_or_else(|e| panic!("match {}: {e}", fixture.file));
    // The snapshot must pin a real detection: the own template
    // matched at the golden IoU bar (the P2-030 gate, same bar).
    let best_own = matches
        .iter()
        .filter(|m| m.template == fixture.template)
        .map(|m| box_iou(m.bbox, fixture.bbox))
        .fold(0.0f64, f64::max);
    assert!(
        best_own >= GOLDEN_IOU,
        "{} (template {}): best own-template IoU {:.4} < {:.1}",
        fixture.file,
        fixture.template,
        best_own,
        GOLDEN_IOU
    );
    let regions = regions_from_matches(&pack, &matches);
    assert!(
        !regions.is_empty(),
        "matcher returned no regions on {}",
        fixture.file
    );
    let result = DetectionResult::new(
        image.width(),
        image.height(),
        regions,
        Some(pack.version),
        BTreeMap::new(),
        DetectionThresholds {
            match_thresholds: match_thresholds(&pack),
            ..Default::default()
        },
        fixture_timings(),
    );
    result.validate().expect("built result validates");
    insta::assert_json_snapshot!(result.to_json());
}

#[test]
fn detection_result_clean_empty() {
    let manifest = load_manifest();
    let pack = load_pack();
    let priors = PositionPriors::default();
    let clean = manifest.clean.first().expect("pack has a clean fixture");
    let image = load_fixture(&clean.file);
    let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
        .unwrap_or_else(|e| panic!("match {}: {e}", clean.file));
    assert!(
        matches.is_empty(),
        "{}: expected zero matches, got {}",
        clean.file,
        matches.len()
    );
    let result = DetectionResult::new(
        image.width(),
        image.height(),
        vec![],
        Some(pack.version),
        BTreeMap::new(),
        DetectionThresholds {
            match_thresholds: match_thresholds(&pack),
            ..Default::default()
        },
        fixture_timings(),
    );
    result.validate().expect("built result validates");
    insta::assert_json_snapshot!(result.to_json());
}

#[test]
fn detection_result_full_options() {
    // Hand-built: every optional field populated except
    // `pack_version` (absent — pins the skip) and `model_versions`
    // (empty — no model ran, and no version is invented; see the
    // module docs). Thresholds are the real P2-035/P2-037 defaults
    // (bin 0.3, box 0.5, unclip 2.0, overlay 0.30).
    let result = DetectionResult::new(
        100,
        80,
        vec![Region {
            shape: RegionShape::Box {
                x: 10,
                y: 20,
                width: 30,
                height: 40,
            },
            kind: RegionKind::Text,
            confidence: 0.82,
            source_model: Some("pp-ocrv5-mobile-det".to_string()),
        }],
        None,
        BTreeMap::new(),
        DetectionThresholds {
            match_thresholds: BTreeMap::from([("badge-ai-generated".to_string(), 0.8)]),
            text_bin_thresh: Some(0.3),
            text_box_thresh: Some(0.5),
            text_unclip_ratio: Some(2.0),
            overlay_threshold: Some(0.3),
        },
        DetectionTimings {
            match_ms: Some(40),
            text_detect_ms: Some(320),
            overlay_ms: Some(5),
            total_ms: 365,
        },
    );
    result.validate().expect("built result validates");
    insta::assert_json_snapshot!(result.to_json());
}
