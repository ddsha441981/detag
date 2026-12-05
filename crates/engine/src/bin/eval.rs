//! `pf-eval` — dev-only detection-eval tool (P2-028, ADR-0092).
//!
//! Usage: `pf-eval` (human summary) or `pf-eval --json` (one JSON
//! object on stdout); `pf-eval --overlay [--json]` (P2-037,
//! ADR-0100) runs the overlay-vs-scene ablation instead: it
//! classifies the ground-truth box of every text fixture in the
//! overlay pack (32 overlay positives) and every fixture in the
//! scene-text pack (32 scene negatives) and reports one
//! precision/recall/F1 row per heuristic alone, the combined
//! equal-weight score, and the combined score without the
//! position prior. Human mode prints the ablation table as
//! Markdown (the committed copy is
//! `docs/eval/overlay-ablation-p2-037.md`); `--json` prints one
//! JSON object. The overlay run has NO pass/fail gate: the
//! numbers are the measurement, and the upgrade/tuning ticket
//! (P2-040) judges the delta.
//!
//! Runs [`match_pack_with_priors`] (`top_k` 4, default priors) over
//! the P2-026 detection-eval fixture pack (68 fixtures: 64 marked +
//! 4 clean) with the pinned prod pack
//! ([`TemplatePack::load_pinned`], `PF_TEMPLATE_PACK_VERSION`) and
//! reports badge precision/recall on the synthetic set:
//!
//! * TP — a badge fixture whose OWN template matches at IoU `>= 0.8`
//!   with the manifest box (the P2-030 golden threshold, already in
//!   the kit; at most one TP per fixture).
//! * FP — every other returned match: wrong template on any fixture,
//!   any match on a clean fixture, an own-template badge match below
//!   IoU 0.8 (a claimed detection that fails the bar), and any match
//!   on a text fixture (text fixtures are negative controls until
//!   P2-035 — the NCC matcher never matches a text template on its
//!   own fixture, ADR-0091).
//! * FN — a badge fixture with no TP.
//!
//! Precision = TP / (TP + FP); recall = TP / (TP + FN). Precision is
//! 1.0 when nothing was returned at all (no false claim made);
//! recall is 0.0 when no badge fixture was detected.
//!
//! This tool has NO pass/fail gate: the upgrade procedure (guide
//! `docs/03-ARCHITECTURE/09-template-registry-versioning.md`) runs
//! `just eval` before/after a pack upgrade and the upgrade ticket
//! judges the delta (no P/R regression). The golden gate belongs to
//! P2-030. Dev-only tool; it is NOT the pf-engine CLI (P2-084) and
//! claims nothing about the Phase 2 exit gate.
//!
//! Exit codes: 0 on success, 2 on wrong arguments, 1 on any
//! load/match failure (message on stderr).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use detag_core::config::Settings;
use detag_engine::detect::{match_pack_with_priors, PositionPriors};
use detag_engine::overlay::{classify, OverlayConfig, OverlayFeatures};
use detag_engine::template_pack::TemplatePack;
use detag_engine::textdet::TextBox;
use serde::Deserialize;

const USAGE: &str = "usage: pf-eval [--json] | pf-eval --overlay [--json]";

/// `top_k` per template for the eval run (ADR-0091, same as
/// `pf-calibrate`).
const TOP_K: usize = 4;

/// A match counts as a detection of its fixture at this IoU (the
/// P2-030 golden threshold).
const DETECTION_IOU: f64 = 0.8;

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
    #[serde(default)]
    background: String,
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

/// One returned match, reduced to what the scorer needs.
#[derive(Debug, Clone, Copy)]
struct ScoredMatch<'a> {
    template: &'a str,
    iou_with_own_box: Option<f64>,
}

/// Badge precision/recall over the synthetic eval set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EvalCounts {
    /// Badge fixtures in the set.
    badge_fixtures: u32,
    /// Badge fixtures detected (own template, IoU >= 0.8).
    tp: u32,
    /// Returned matches that are not a TP.
    fp: u32,
    /// Badge fixtures with no TP.
    fn_: u32,
}

impl EvalCounts {
    fn precision(&self) -> f64 {
        let denom = u64::from(self.tp) + u64::from(self.fp);
        if denom == 0 {
            1.0
        } else {
            f64::from(self.tp) / denom as f64
        }
    }

    fn recall(&self) -> f64 {
        let denom = u64::from(self.tp) + u64::from(self.fn_);
        if denom == 0 {
            0.0
        } else {
            f64::from(self.tp) / denom as f64
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let (overlay, json) = match args.as_slice() {
        [] => (false, false),
        [a] if a == "--json" => (false, true),
        [a] if a == "--overlay" => (true, false),
        [a, b] if a == "--overlay" && b == "--json" => (true, true),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = if overlay {
        run_overlay(json)
    } else {
        run(json)
    };
    match result {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("pf-eval: error: {message}");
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

fn run(json: bool) -> Result<String, String> {
    let settings = Settings::load().map_err(|e| format!("load settings: {e}"))?;
    let pack_dir = repo_root().join("templates").join("prod");
    let pack = TemplatePack::load_pinned(&pack_dir, settings.template_pack_version)
        .map_err(|e| format!("load prod pack: {e}"))?;
    let manifest_text = fs::read_to_string(eval_dir().join("manifest.json"))
        .map_err(|e| format!("read eval manifest: {e}"))?;
    let manifest: EvalManifest =
        serde_json::from_str(&manifest_text).map_err(|e| format!("parse eval manifest: {e}"))?;
    let priors = PositionPriors::default();

    let mut counts = EvalCounts {
        badge_fixtures: 0,
        tp: 0,
        fp: 0,
        fn_: 0,
    };
    for fixture in &manifest.fixtures {
        let image = load_fixture(&fixture.file)?;
        let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
            .map_err(|e| format!("match {}: {e}", fixture.file))?;
        let scored: Vec<ScoredMatch<'_>> = matches
            .iter()
            .map(|m| {
                let is_own = m.template == fixture.template;
                ScoredMatch {
                    template: &m.template,
                    iou_with_own_box: if is_own {
                        Some(box_iou(m.bbox, fixture.bbox))
                    } else {
                        None
                    },
                }
            })
            .collect();
        let (tp, fp) = score_marked_fixture(&fixture.kind, &fixture.template, &scored);
        if fixture.kind == "badge" {
            counts.badge_fixtures += 1;
            counts.tp += u32::from(tp);
            if !tp {
                counts.fn_ += 1;
            }
        }
        counts.fp += fp;
    }
    // Clean fixtures: every returned match is a false positive
    // (there is nothing to detect).
    for clean in &manifest.clean {
        let image = load_fixture(&clean.file)?;
        let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
            .map_err(|e| format!("match {}: {e}", clean.file))?;
        counts.fp += matches.len() as u32;
    }

    let total = manifest.fixtures.len() + manifest.clean.len();
    if json {
        Ok(format!(
            "{{\"detector_id\":\"{}\",\"pack_version\":{},\"fixtures\":{},\"badge_fixtures\":{},\"tp\":{},\"fp\":{},\"fn\":{},\"precision\":{:.4},\"recall\":{:.4}}}",
            pack.detector_id(),
            pack.version,
            total,
            counts.badge_fixtures,
            counts.tp,
            counts.fp,
            counts.fn_,
            counts.precision(),
            counts.recall(),
        ))
    } else {
        Ok(format!(
            "eval OK: {} ({} fixtures: {} badge, {} clean) — TP {} / FP {} / FN {} — precision {:.4}, recall {:.4} (IoU >= {:.1})",
            pack.detector_id(),
            total,
            counts.badge_fixtures,
            manifest.clean.len(),
            counts.tp,
            counts.fp,
            counts.fn_,
            counts.precision(),
            counts.recall(),
            DETECTION_IOU,
        ))
    }
}

fn scene_eval_dir() -> PathBuf {
    repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
        .join("detect-eval-scene")
}

/// One overlay-eval sample: a ground-truth box with its true class
/// (overlay text fixture = positive, scene-text fixture = negative).
struct OverlaySample {
    is_overlay: bool,
    background: String,
    features: OverlayFeatures,
    score: f32,
}

/// One ablation row: a single feature (or a combination)
/// thresholded into overlay/scene decisions over the paired set.
#[derive(Debug, Clone, Copy)]
struct AblationRow {
    name: &'static str,
    tp: u32,
    fp: u32,
    tn: u32,
    fn_: u32,
}

impl AblationRow {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            tp: 0,
            fp: 0,
            tn: 0,
            fn_: 0,
        }
    }

    fn add(&mut self, truth_is_overlay: bool, predicted_overlay: bool) {
        match (truth_is_overlay, predicted_overlay) {
            (true, true) => self.tp += 1,
            (false, true) => self.fp += 1,
            (false, false) => self.tn += 1,
            (true, false) => self.fn_ += 1,
        }
    }

    fn precision(&self) -> f64 {
        let denom = u64::from(self.tp) + u64::from(self.fp);
        if denom == 0 {
            1.0
        } else {
            f64::from(self.tp) / denom as f64
        }
    }

    fn recall(&self) -> f64 {
        let denom = u64::from(self.tp) + u64::from(self.fn_);
        if denom == 0 {
            0.0
        } else {
            f64::from(self.tp) / denom as f64
        }
    }

    fn f1(&self) -> f64 {
        let p = self.precision();
        let r = self.recall();
        if p + r == 0.0 {
            0.0
        } else {
            2.0 * p * r / (p + r)
        }
    }

    fn accuracy(&self) -> f64 {
        let total =
            u64::from(self.tp) + u64::from(self.fp) + u64::from(self.tn) + u64::from(self.fn_);
        if total == 0 {
            0.0
        } else {
            (u64::from(self.tp) + u64::from(self.tn)) as f64 / total as f64
        }
    }
}

/// Overlay-vs-scene ablation (P2-037, ADR-0100): classify the
/// ground-truth box of every overlay text fixture (positive) and
/// every scene-text fixture (negative) and report one row per
/// heuristic alone (thresholded at 0.5, each feature's scale
/// midpoint), the combined equal-weight score, and the combined
/// score without the position prior (both at the configured
/// threshold). No pass/fail gate — the numbers are the measurement.
fn run_overlay(json: bool) -> Result<String, String> {
    let settings = Settings::load().map_err(|e| format!("load settings: {e}"))?;
    let config =
        OverlayConfig::from_settings(&settings).map_err(|e| format!("overlay config: {e}"))?;
    let overlay_text = fs::read_to_string(eval_dir().join("manifest.json"))
        .map_err(|e| format!("read eval manifest: {e}"))?;
    let overlay_manifest: EvalManifest =
        serde_json::from_str(&overlay_text).map_err(|e| format!("parse eval manifest: {e}"))?;
    let scene_text = fs::read_to_string(scene_eval_dir().join("manifest.json"))
        .map_err(|e| format!("read scene manifest: {e}"))?;
    let scene_manifest: OverlayManifest =
        serde_json::from_str(&scene_text).map_err(|e| format!("parse scene manifest: {e}"))?;

    let mut samples: Vec<OverlaySample> = Vec::new();
    for fixture in overlay_manifest
        .fixtures
        .iter()
        .filter(|f| f.kind == "text")
    {
        samples.push(classify_fixture(&eval_dir(), fixture, true, &config)?);
    }
    for fixture in &scene_manifest.fixtures {
        samples.push(classify_fixture(
            &scene_eval_dir(),
            fixture,
            false,
            &config,
        )?);
    }
    let positives = samples.iter().filter(|s| s.is_overlay).count();
    let negatives = samples.len() - positives;
    if positives == 0 || negatives == 0 {
        return Err("overlay eval needs both classes (overlay + scene fixtures)".to_string());
    }

    // Single-feature rows at 0.5 (each feature's scale midpoint);
    // combined rows at the configured threshold.
    let mut rows = vec![
        AblationRow::new("uniformity"),
        AblationRow::new("edge_excess"),
        AblationRow::new("position"),
        AblationRow::new("contrast"),
        AblationRow::new("combined"),
        AblationRow::new("combined_no_position"),
    ];
    for sample in &samples {
        let f = sample.features;
        let values = [
            f.uniformity,
            f.edge_excess,
            f.position,
            f.contrast,
            sample.score,
            (f.uniformity + f.edge_excess + f.contrast) / 3.0,
        ];
        for (row, value) in rows.iter_mut().zip(values) {
            let threshold = if row.name.starts_with("combined") {
                config.threshold
            } else {
                0.5
            };
            row.add(sample.is_overlay, value >= threshold);
        }
    }

    // Per-background accuracy of the combined row.
    let mut per_background: Vec<(&str, u32, u32)> = Vec::new();
    for background in ["flat-light", "flat-dark", "gradient-h", "noise-blocks"] {
        let total = samples
            .iter()
            .filter(|s| s.background == background)
            .count() as u32;
        let correct = samples
            .iter()
            .filter(|s| s.background == background)
            .filter(|s| (s.score >= config.threshold) == s.is_overlay)
            .count() as u32;
        per_background.push((background, correct, total));
    }

    if json {
        let mut out = format!(
            "{{\"threshold\":{},\"positives\":{},\"negatives\":{},\"rows\":[",
            config.threshold, positives, negatives
        );
        for (i, row) in rows.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"row\":\"{}\",\"tp\":{},\"fp\":{},\"tn\":{},\"fn\":{},\"precision\":{:.4},\"recall\":{:.4},\"f1\":{:.4},\"accuracy\":{:.4}}}",
                row.name, row.tp, row.fp, row.tn, row.fn_, row.precision(), row.recall(), row.f1(), row.accuracy()
            ));
        }
        out.push_str("],\"per_background\":[");
        for (i, (background, correct, total)) in per_background.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"background\":\"{background}\",\"correct\":{correct},\"total\":{total}}}"
            ));
        }
        out.push_str("]}");
        return Ok(out);
    }

    let mut out = String::from("# Overlay-vs-scene ablation (P2-037)\n\n");
    out.push_str(&format!(
        "> Generated by `pf-eval --overlay` (ADR-0100). {positives} overlay text fixtures \
         (positives) + {negatives} scene-text fixtures (negatives), ground-truth boxes, \
         threshold {:.2} (`PF_ENGINE_OVERLAY_THRESHOLD`). Single-feature rows are thresholded \
         at 0.5 (each feature's scale midpoint); combined rows at the configured threshold. \
         No pass/fail gate — the numbers are the measurement; P2-040 tunes weights/threshold.\n\n",
        config.threshold
    ));
    out.push_str("| row | TP | FP | TN | FN | precision | recall | F1 | accuracy |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for row in &rows {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {:.4} | {:.4} | {:.4} | {:.4} |\n",
            row.name,
            row.tp,
            row.fp,
            row.tn,
            row.fn_,
            row.precision(),
            row.recall(),
            row.f1(),
            row.accuracy()
        ));
    }
    out.push_str("\n## Per-background accuracy (combined row)\n\n");
    out.push_str("| background | correct | total |\n| --- | --- | --- |\n");
    for (background, correct, total) in &per_background {
        out.push_str(&format!("| {background} | {correct} | {total} |\n"));
    }
    out.push_str(
        "\n## Notes\n\n\
         - `position` scores exactly chance (0.5000 accuracy): the placement grid is balanced \
         across classes, so the prior cannot discriminate on this set — it stays in the score \
         because real overlay marks are corner/bottom biased while scene text is not.\n\
         - `combined_no_position` beats `combined` on this set for the same reason: all 16 corner \
         scene fixtures cross the threshold on the position prior alone.\n\
         - Noise-blocks centre overlays are the hard case (scores ~0.11): no prior, no uniform \
         background, low contrast. Gradient-h overlays lose on uniformity + contrast (the ramp \
         breaks the global-median split).\n",
    );
    Ok(out)
}

fn classify_fixture(
    dir: &std::path::Path,
    fixture: &EvalFixture,
    is_overlay: bool,
    config: &OverlayConfig,
) -> Result<OverlaySample, String> {
    let path = dir.join(&fixture.file);
    let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let image = image::load_from_memory(&bytes)
        .map_err(|e| format!("decode {}: {e}", path.display()))?
        .to_rgb8();
    let bbox = TextBox {
        x: fixture.bbox.x,
        y: fixture.bbox.y,
        width: fixture.bbox.w,
        height: fixture.bbox.h,
        score: 1.0,
    };
    let scored =
        classify(&image, &bbox, config).map_err(|e| format!("classify {}: {e}", fixture.file))?;
    Ok(OverlaySample {
        is_overlay,
        background: fixture.background.clone(),
        features: scored.features,
        score: scored.score,
    })
}

/// Scene-text manifest: same fixture shape as the overlay pack,
/// no clean controls.
#[derive(Debug, Deserialize)]
struct OverlayManifest {
    fixtures: Vec<EvalFixture>,
}

/// Score one marked fixture: returns (is TP, FP count). A badge
/// fixture is a TP iff its own template matches at IoU >= 0.8;
/// every other returned match on the fixture is an FP. A text
/// fixture is a negative control: every returned match on it is
/// an FP (text detection belongs to P2-035).
fn score_marked_fixture(
    kind: &str,
    own_template: &str,
    matches: &[ScoredMatch<'_>],
) -> (bool, u32) {
    let mut tp = false;
    let mut fp = 0;
    for m in matches {
        let is_own = m.template == own_template;
        if kind == "badge"
            && is_own
            && !tp
            && m.iou_with_own_box.is_some_and(|iou| iou >= DETECTION_IOU)
        {
            tp = true;
        } else {
            fp += 1;
        }
    }
    (tp, fp)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scored(template: &'static str, iou: Option<f64>) -> ScoredMatch<'static> {
        ScoredMatch {
            template,
            iou_with_own_box: iou,
        }
    }

    #[test]
    fn badge_own_match_at_threshold_is_tp() {
        let (tp, fp) = score_marked_fixture("badge", "badge-ai", &[scored("badge-ai", Some(0.9))]);
        assert!(tp);
        assert_eq!(fp, 0);
    }

    #[test]
    fn badge_own_match_below_threshold_is_fp_not_tp() {
        let (tp, fp) = score_marked_fixture("badge", "badge-ai", &[scored("badge-ai", Some(0.5))]);
        assert!(!tp);
        assert_eq!(fp, 1);
    }

    #[test]
    fn badge_wrong_template_is_fp_and_no_tp() {
        let (tp, fp) = score_marked_fixture("badge", "badge-ai", &[scored("text-ai", None)]);
        assert!(!tp);
        assert_eq!(fp, 1);
    }

    #[test]
    fn badge_second_own_match_is_fp() {
        // Two own-template matches at/above threshold: the first is
        // the TP, the second is a duplicate claim, so an FP.
        let (tp, fp) = score_marked_fixture(
            "badge",
            "badge-ai",
            &[scored("badge-ai", Some(1.0)), scored("badge-ai", Some(0.9))],
        );
        assert!(tp);
        assert_eq!(fp, 1);
    }

    #[test]
    fn text_fixture_matches_are_all_fp() {
        let (tp, fp) = score_marked_fixture("text", "text-ai", &[scored("text-ai", Some(1.0))]);
        assert!(!tp);
        assert_eq!(fp, 1);
    }

    #[test]
    fn precision_recall_edges() {
        let empty = EvalCounts {
            badge_fixtures: 0,
            tp: 0,
            fp: 0,
            fn_: 0,
        };
        assert_eq!(empty.precision(), 1.0);
        assert_eq!(empty.recall(), 0.0);
        let perfect = EvalCounts {
            badge_fixtures: 32,
            tp: 32,
            fp: 0,
            fn_: 0,
        };
        assert_eq!(perfect.precision(), 1.0);
        assert_eq!(perfect.recall(), 1.0);
        let mixed = EvalCounts {
            badge_fixtures: 32,
            tp: 30,
            fp: 6,
            fn_: 2,
        };
        assert!((mixed.precision() - 30.0 / 36.0).abs() < 1e-12);
        assert!((mixed.recall() - 30.0 / 32.0).abs() < 1e-12);
    }
}
