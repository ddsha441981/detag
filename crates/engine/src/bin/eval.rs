//! `pf-eval` — dev-only detection-eval tool (P2-028, ADR-0092).
//!
//! Usage: `pf-eval` (human summary) or `pf-eval --json` (one JSON
//! object on stdout).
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
use detag_engine::template_pack::TemplatePack;
use serde::Deserialize;

const USAGE: &str = "usage: pf-eval [--json]";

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
    let json = match args.as_slice() {
        [] => false,
        [a] if a == "--json" => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(json) {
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
