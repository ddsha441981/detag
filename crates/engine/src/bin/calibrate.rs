//! `pf-calibrate` — dev-only calibration tool (P2-027, ADR-0091).
//!
//! Usage: `pf-calibrate` (regenerate the committed calibration
//! file) or `pf-calibrate --check` (re-fit from the committed
//! dataset and fail if the params drift).
//!
//! The regenerate run loads the committed prod template pack
//! (pinned to `PF_TEMPLATE_PACK_VERSION`, P2-028 —
//! [`TemplatePack::load_pinned`] refuses a mismatched pack) +
//! the P2-026 detection-eval fixture pack, runs
//! [`match_pack_with_priors`] (`top_k` 4, default priors) over
//! all 68 fixtures, labels every returned match (positive iff a
//! badge fixture's own template at IoU `>= 0.5` with the
//! manifest box; a text template on its own text fixture is out
//! of scope and excluded; every other returned match is
//! negative), fits the penalized logistic calibration, and
//! writes `crates/engine/tests/fixtures/detect-eval/
//! calibration.json`. Dev-only tool; it is NOT the pf-engine CLI
//! (P2-084) and claims nothing about the Phase 2 exit gate.
//!
//! Exit codes: 0 on success, 2 on wrong arguments, 1 on any
//! load/match/fit/write failure (message on stderr).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use detag_core::config::Settings;
use detag_engine::calibration::{
    Calibration, CalibrationData, CalibrationDataset, CalibrationPoint, CalibrationPolicy,
    CALIBRATION_CHECK_TOLERANCE,
};
use detag_engine::detect::{match_pack_with_priors, PositionPriors};
use detag_engine::template_pack::{TemplateKind, TemplatePack};
use serde::Deserialize;

const USAGE: &str = "usage: pf-calibrate [--check]";

/// `top_k` per template for the eval run (ADR-0091).
const TOP_K: usize = 4;

/// A match counts as the fixture's own detection at this IoU.
const POSITIVE_IOU: f64 = 0.5;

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

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let check = match args.as_slice() {
        [] => false,
        [a] if a == "--check" => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(check) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("pf-calibrate: error: {message}");
            ExitCode::from(1)
        }
    }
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

fn run(check: bool) -> Result<String, String> {
    let out_path = eval_dir().join("calibration.json");
    if check {
        let text = fs::read_to_string(&out_path)
            .map_err(|e| format!("read {}: {e}", out_path.display()))?;
        let data: CalibrationData =
            serde_json::from_str(&text).map_err(|e| format!("parse calibration.json: {e}"))?;
        data.validate()
            .map_err(|e| format!("validate calibration.json: {e}"))?;
        let refit = data.refit().map_err(|e| format!("refit: {e}"))?;
        let dslope = (f64::from(refit.slope) - f64::from(data.calibration.slope)).abs();
        let dintercept = (f64::from(refit.intercept) - f64::from(data.calibration.intercept)).abs();
        if dslope > CALIBRATION_CHECK_TOLERANCE || dintercept > CALIBRATION_CHECK_TOLERANCE {
            return Err(format!(
                "calibration.json drifts from a re-fit of its dataset (slope diff {dslope:.2e}, intercept diff {dintercept:.2e} > {CALIBRATION_CHECK_TOLERANCE:.0e}); run `just calibrate` to regenerate"
            ));
        }
        return Ok(format!(
            "calibrate-check OK: {} points ({} positive, {} negative), slope {:.4}, intercept {:.4}, boundary {:.4}",
            data.dataset.points.len(),
            data.dataset.positive_count,
            data.dataset.negative_count,
            data.calibration.slope,
            data.calibration.intercept,
            data.calibration.decision_boundary()
        ));
    }

    let pack_dir = repo_root().join("templates").join("prod");
    let settings = Settings::load().map_err(|e| format!("load settings: {e}"))?;
    let pack = TemplatePack::load_pinned(&pack_dir, settings.template_pack_version)
        .map_err(|e| format!("load prod pack: {e}"))?;
    let manifest_text = fs::read_to_string(eval_dir().join("manifest.json"))
        .map_err(|e| format!("read eval manifest: {e}"))?;
    let manifest: EvalManifest =
        serde_json::from_str(&manifest_text).map_err(|e| format!("parse eval manifest: {e}"))?;
    let priors = PositionPriors::default();

    let mut points: Vec<CalibrationPoint> = Vec::new();
    // Marked fixtures, ALL returned matches (ADR-0091): the
    // badge-only fit was attempted first and failed — the full
    // 68-fixture run produced zero badge negatives, so a
    // badge-only dataset is single-class and `fit` fails closed
    // (`SingleClass`). The committed fit therefore uses every
    // returned match: positive iff a BADGE fixture's own
    // template at IoU >= 0.5 with its box (measured badge-only
    // in practice — text templates never match their own
    // fixture); a text template matching its OWN text fixture
    // at the box is out of scope (P2-035 text calibration) and
    // is excluded, not labelled; every other returned match —
    // wrong template, or any template on a text fixture — is a
    // negative (a false detection claim).
    for fixture in &manifest.fixtures {
        let image = load_fixture(&fixture.file)?;
        let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
            .map_err(|e| format!("match {}: {e}", fixture.file))?;
        for m in &matches {
            let is_own = m.template == fixture.template;
            let iou = if is_own {
                Some(box_iou(m.bbox, fixture.bbox))
            } else {
                None
            };
            if m.kind == TemplateKind::Text && is_own && iou.is_some_and(|v| v >= POSITIVE_IOU) {
                // Text template on its own text fixture: correct
                // for the text detector, out of scope here.
                continue;
            }
            let label = fixture.kind == "badge" && is_own && iou.is_some_and(|v| v >= POSITIVE_IOU);
            points.push(CalibrationPoint {
                fixture: fixture.file.clone(),
                template: m.template.clone(),
                score: m.score,
                prior_boost: m.prior_boost,
                label,
                iou: if label { iou } else { None },
            });
        }
    }
    // Clean fixtures: every returned match is a false positive
    // (there is nothing to detect).
    for clean in &manifest.clean {
        let image = load_fixture(&clean.file)?;
        let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
            .map_err(|e| format!("match {}: {e}", clean.file))?;
        for m in &matches {
            points.push(CalibrationPoint {
                fixture: clean.file.clone(),
                template: m.template.clone(),
                score: m.score,
                prior_boost: m.prior_boost,
                label: false,
                iou: None,
            });
        }
    }

    let dataset = CalibrationDataset::new(points);
    let calibration = Calibration::fit(&dataset.scores()).map_err(|e| format!("fit: {e}"))?;
    let data = CalibrationData {
        generator: "pf-calibrate".to_string(),
        generator_version: 1,
        source: "synthesized".to_string(),
        pack: pack.pack.clone(),
        pack_version: pack.version,
        detector_id: pack.detector_id(),
        kind: "all".to_string(),
        matcher: "match_pack_with_priors".to_string(),
        top_k: TOP_K,
        priors: "default".to_string(),
        calibration,
        policy: CalibrationPolicy::default(),
        dataset,
    };
    data.validate().map_err(|e| format!("validate: {e}"))?;
    let json = serde_json::to_string_pretty(&data).map_err(|e| format!("serialize: {e}"))?;
    fs::write(&out_path, format!("{json}\n"))
        .map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(format!(
        "wrote {} ({} points: {} positive, {} negative; slope {:.4}, intercept {:.4}, boundary {:.4} raw score, accept >= {:.2})",
        out_path.display(),
        data.dataset.points.len(),
        data.dataset.positive_count,
        data.dataset.negative_count,
        data.calibration.slope,
        data.calibration.intercept,
        data.calibration.decision_boundary(),
        data.policy.accept
    ))
}

fn load_fixture(file: &str) -> Result<image::RgbaImage, String> {
    let path = eval_dir().join(file);
    let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    image::load_from_memory(&bytes)
        .map_err(|e| format!("decode {}: {e}", path.display()))
        .map(|img| img.to_rgba8())
}

/// IoU of a match box (decoded space) against a manifest box.
fn box_iou(a: detag_engine::spaces::Box2<detag_engine::spaces::Decoded>, b: EvalBox) -> f64 {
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
