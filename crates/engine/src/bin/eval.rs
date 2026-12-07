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
//! `pf-eval --tune [--json]` (P2-040, ADR-0103) is the threshold
//! tuning harness: it sweeps the two tunable detector thresholds
//! over the synthetic sets and reports precision/recall/F1 per
//! threshold — the badge NCC threshold (one matcher pass per
//! fixture at a 0.50 floor, then one P/R/F1 row per grid threshold
//! scored from that pass) and the overlay classifier threshold
//! (one classify pass per fixture, then one row per grid
//! threshold for the combined score and for the combined score
//! without the position prior). Human mode prints the tuning
//! tables as Markdown (the committed copy is
//! `docs/eval/threshold-tuning-p2-040.md`); `--json` prints one
//! JSON object. The harness measures only: it changes NO
//! threshold — a threshold change is a pack/config change and
//! goes through the registry-versioning procedure. It also fits
//! NO weights (ADR-0100: four weights fitted to 64 fixtures
//! would be overfitting); the overlay weights stay equal.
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
use detag_engine::detect::{match_pack_with_priors, match_pack_with_threshold, PositionPriors};
use detag_engine::overlay::{classify, OverlayConfig, OverlayFeatures};
use detag_engine::template_pack::{TemplateKind, TemplatePack};
use detag_engine::textdet::TextBox;
use serde::Deserialize;

// `pf-eval --logo [--json] [--dir DIR]` (P2-041, ADR-0104) is
// the logo spike eval: it runs the shipped NCC heuristics
// ([`match_pack_with_priors`], top_k 4, default priors, the
// pack's own per-template thresholds) over the synthetic logo
// dataset (`crates/engine/tests/fixtures/logo-dataset`, 520
// marked + 4 clean) and reports precision/recall/F1 overall,
// per origin (known pack templates vs novel logo styles), and
// per (origin, variant) leg. A marked fixture is a TP iff ANY
// returned match lands on its ground-truth box at IoU >= 0.8
// (any template — a novel logo has no pack template, so only a
// location detection can count); every other returned match on
// a marked fixture is an FP, and every match on a clean fixture
// is an FP (clean FPs count toward the overall row only — clean
// fixtures have no variant leg). Human mode prints the table as
// Markdown (the committed copy is
// `docs/eval/logo-spike-p2-041.md`); `--json` prints one JSON
// object. `--dir` runs the eval over a different dataset dir
// (same manifest shape) — the integration test uses it on a
// generated subset, so the full 524-fixture run (~50 min) stays
// a measurement run, not a gate. No pass/fail gate: the numbers
// are the ADR-0104 decision input.
const USAGE: &str =
    "usage: pf-eval [--json] | pf-eval --overlay [--json] | pf-eval --tune [--json] | pf-eval --logo [--json] [--dir DIR]";

/// `top_k` per template for the eval run (ADR-0091, same as
/// `pf-calibrate`).
const TOP_K: usize = 4;

/// A match counts as a detection of its fixture at this IoU (the
/// P2-030 golden threshold).
const DETECTION_IOU: f64 = 0.8;

/// Floor threshold for the badge tuning sweep (P2-040, ADR-0103):
/// one matcher pass per fixture at this floor, then one P/R/F1
/// row per grid threshold scored from that pass. The floor is
/// below every grid point, so the floor run returns every match
/// any grid threshold would return (see
/// [`match_pack_with_threshold`]).
const BADGE_FLOOR: f32 = 0.50;

/// Badge sweep grid: 0.50..=0.95 in 0.05 steps. The pack's badge
/// threshold (0.80) is on the grid.
const BADGE_GRID_STEPS: usize = 10;

/// Overlay sweep grid: 0.00..=1.00 in 0.05 steps. The configured
/// overlay threshold (0.30) is on the grid. The 0.00/1.00
/// endpoints are degenerate classifiers (decide everything one
/// way) — they are shown for the curve shape but are NOT tuning
/// candidates (see [`recommend_threshold`]).
const OVERLAY_GRID_STEPS: usize = 21;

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
    /// Raw NCC score + position-prior boost — the matcher's keep
    /// decision (`effective >= threshold`). The sweep scores
    /// per-threshold from this one value.
    effective: f32,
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
    // `--logo` takes optional flags, so it parses separately from
    // the exact-slice modes above: `--logo [--json] [--dir DIR]`
    // in any order after `--logo`; anything else is usage exit 2.
    if args.first().map(String::as_str) == Some("--logo") {
        let mut json = false;
        let mut dir: Option<PathBuf> = None;
        let mut rest = args[1..].iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--json" => json = true,
                "--dir" => {
                    dir = Some(PathBuf::from(match rest.next() {
                        Some(value) => value,
                        None => {
                            eprintln!("{USAGE}");
                            return ExitCode::from(2);
                        }
                    }));
                }
                _ => {
                    eprintln!("{USAGE}");
                    return ExitCode::from(2);
                }
            }
        }
        return match run_logo(json, dir.as_deref()) {
            Ok(summary) => {
                println!("{summary}");
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("pf-eval: error: {message}");
                ExitCode::from(1)
            }
        };
    }
    let mode = match args.as_slice() {
        [] => ("run", false),
        [a] if a == "--json" => ("run", true),
        [a] if a == "--overlay" => ("overlay", false),
        [a, b] if a == "--overlay" && b == "--json" => ("overlay", true),
        [a] if a == "--tune" => ("tune", false),
        [a, b] if a == "--tune" && b == "--json" => ("tune", true),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match mode {
        ("overlay", json) => run_overlay(json),
        ("tune", json) => run_tune(json),
        (_, json) => run(json),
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
                    effective: m.score + m.prior_boost,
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

fn logo_eval_dir() -> PathBuf {
    repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
        .join("logo-dataset")
}

/// One logo-dataset fixture: a logo to find, with its origin and
/// variant. The manifest carries more fields (sha256, box, scale,
/// yolo_class, ...); serde ignores the ones this tool does not need.
#[derive(Debug, Deserialize)]
struct LogoFixture {
    file: String,
    origin: String,
    variant: String,
    #[serde(rename = "box")]
    bbox: EvalBox,
}

/// Logo-dataset manifest: marked fixtures + clean controls.
#[derive(Debug, Deserialize)]
struct LogoManifest {
    fixtures: Vec<LogoFixture>,
    clean: Vec<EvalClean>,
}

/// P/R/F1 counts for one logo-eval row (overall, one origin, or
/// one (origin, variant) leg).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LogoCounts {
    marked: u32,
    tp: u32,
    fp: u32,
    fn_: u32,
}

impl LogoCounts {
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
        f1_of(self.precision(), self.recall())
    }
}

/// Find-or-create the counts row for `key`, in first-seen order
/// (the manifest order is deterministic, so the row order is too).
fn counts_for<'a>(rows: &'a mut Vec<(String, LogoCounts)>, key: &str) -> &'a mut LogoCounts {
    if let Some(pos) = rows.iter().position(|(k, _)| k == key) {
        return &mut rows[pos].1;
    }
    rows.push((key.to_string(), LogoCounts::default()));
    &mut rows.last_mut().expect("just pushed").1
}

/// Score one marked logo fixture: returns (is TP, FP count). A TP
/// is ANY returned match at IoU >= 0.8 with the ground-truth box —
/// the template does not have to be the fixture's own, because a
/// novel logo has no pack template at all; only a location
/// detection can count there. Every other returned match is an FP.
fn score_logo_fixture(bbox: EvalBox, matches: &[detag_engine::detect::Match]) -> (bool, u32) {
    let mut tp = false;
    let mut fp = 0;
    for m in matches {
        if !tp && box_iou(m.bbox, bbox) >= DETECTION_IOU {
            tp = true;
        } else {
            fp += 1;
        }
    }
    (tp, fp)
}

/// Logo spike eval (P2-041, ADR-0104): run the shipped NCC
/// heuristics over the logo dataset and report P/R/F1 overall,
/// per origin, and per (origin, variant) leg. Measures only — no
/// threshold is changed by this tool, and there is no pass/fail
/// gate: the numbers are the ADR-0104 decision input.
fn run_logo(json: bool, dir: Option<&std::path::Path>) -> Result<String, String> {
    let settings = Settings::load().map_err(|e| format!("load settings: {e}"))?;
    let pack_dir = repo_root().join("templates").join("prod");
    let pack = TemplatePack::load_pinned(&pack_dir, settings.template_pack_version)
        .map_err(|e| format!("load prod pack: {e}"))?;
    let dir = dir
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(logo_eval_dir);
    let manifest_text = fs::read_to_string(dir.join("manifest.json"))
        .map_err(|e| format!("read logo manifest: {e}"))?;
    let manifest: LogoManifest =
        serde_json::from_str(&manifest_text).map_err(|e| format!("parse logo manifest: {e}"))?;
    let priors = PositionPriors::default();

    let mut overall = LogoCounts::default();
    let mut origins: Vec<(String, LogoCounts)> = Vec::new();
    let mut legs: Vec<(String, LogoCounts)> = Vec::new();
    for fixture in &manifest.fixtures {
        let path = dir.join(&fixture.file);
        let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let image = image::load_from_memory(&bytes)
            .map_err(|e| format!("decode {}: {e}", path.display()))?
            .to_rgba8();
        let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
            .map_err(|e| format!("match {}: {e}", fixture.file))?;
        let (tp, fp) = score_logo_fixture(fixture.bbox, &matches);
        let leg = format!("{}/{}", fixture.origin, fixture.variant);
        for counts in [
            &mut overall,
            counts_for(&mut origins, &fixture.origin),
            counts_for(&mut legs, &leg),
        ] {
            counts.marked += 1;
            counts.tp += u32::from(tp);
            counts.fp += fp;
            if !tp {
                counts.fn_ += 1;
            }
        }
    }
    // Clean fixtures: every returned match is a false positive.
    // Clean fixtures have no variant leg, so their FPs count toward
    // the overall row only.
    for clean in &manifest.clean {
        let path = dir.join(&clean.file);
        let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let image = image::load_from_memory(&bytes)
            .map_err(|e| format!("decode {}: {e}", path.display()))?
            .to_rgba8();
        let matches = match_pack_with_priors(&image, &pack, TOP_K, &priors)
            .map_err(|e| format!("match {}: {e}", clean.file))?;
        overall.fp += matches.len() as u32;
    }

    if json {
        return Ok(render_logo_json(
            &pack, &manifest, &overall, &origins, &legs,
        ));
    }
    Ok(render_logo_markdown(
        &pack, &manifest, &overall, &origins, &legs,
    ))
}

fn render_logo_counts_json(counts: &LogoCounts) -> String {
    format!(
        "{{\"marked\":{},\"tp\":{},\"fp\":{},\"fn\":{},\"precision\":{:.4},\"recall\":{:.4},\"f1\":{:.4}}}",
        counts.marked,
        counts.tp,
        counts.fp,
        counts.fn_,
        counts.precision(),
        counts.recall(),
        counts.f1()
    )
}

fn render_logo_json(
    pack: &TemplatePack,
    manifest: &LogoManifest,
    overall: &LogoCounts,
    origins: &[(String, LogoCounts)],
    legs: &[(String, LogoCounts)],
) -> String {
    let mut out = format!(
        "{{\"detector_id\":\"{}\",\"pack_version\":{},\"fixtures\":{},\"marked\":{},\"clean\":{},\"overall\":{},\"origins\":[",
        pack.detector_id(),
        pack.version,
        manifest.fixtures.len() + manifest.clean.len(),
        manifest.fixtures.len(),
        manifest.clean.len(),
        render_logo_counts_json(overall),
    );
    for (i, (origin, counts)) in origins.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"origin\":\"{origin}\",\"counts\":{}}}",
            render_logo_counts_json(counts)
        ));
    }
    out.push_str("],\"legs\":[");
    for (i, (leg, counts)) in legs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"leg\":\"{leg}\",\"counts\":{}}}",
            render_logo_counts_json(counts)
        ));
    }
    out.push_str("]}");
    out
}

fn render_logo_markdown(
    pack: &TemplatePack,
    manifest: &LogoManifest,
    overall: &LogoCounts,
    origins: &[(String, LogoCounts)],
    legs: &[(String, LogoCounts)],
) -> String {
    let mut out = String::from("# Logo spike eval (P2-041)\n\n");
    let known = origins
        .iter()
        .find(|(k, _)| k == "known")
        .map(|(_, c)| c.marked)
        .unwrap_or(0);
    let novel = origins
        .iter()
        .find(|(k, _)| k == "novel")
        .map(|(_, c)| c.marked)
        .unwrap_or(0);
    out.push_str(&format!(
        "> Generated by `pf-eval --logo` (ADR-0104) on {}. {} marked fixtures ({} known + {} novel) \
         + {} clean controls, shipped thresholds (per-template pack values), top_k {}, default priors. \
         TP = ANY returned match at IoU >= 0.8 with the ground-truth box (any template — a novel logo \
         has no pack template, so only a location detection can count there); FP = every other returned \
         match on a marked fixture, plus every match on a clean fixture (clean FPs count toward the \
         overall row only — clean fixtures have no variant leg); FN = a marked fixture with no IoU >= 0.8 \
         match. No pass/fail gate — the numbers are the ADR-0104 decision input.\n\n",
        pack.detector_id(),
        manifest.fixtures.len(),
        known,
        novel,
        manifest.clean.len(),
        TOP_K
    ));
    out.push_str("| leg | marked | TP | FP | FN | precision | recall | F1 |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    let mut rows: Vec<(String, LogoCounts)> = vec![("overall".to_string(), *overall)];
    rows.extend(origins.iter().cloned());
    rows.extend(legs.iter().cloned());
    for (leg, counts) in &rows {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {:.4} | {:.4} | {:.4} |\n",
            leg,
            counts.marked,
            counts.tp,
            counts.fp,
            counts.fn_,
            counts.precision(),
            counts.recall(),
            counts.f1()
        ));
    }
    out.push_str(
        "\n## Notes\n\n\
         - The `known/plain` leg must reproduce the easy-set result: plain known fixtures are the same \
         construction as the `just eval` baseline, so a TP below the baseline's 32/32 badge recall would \
         mean the dataset (not the matcher) changed.\n\
         - The `novel/*` legs have no pack template by construction, so their TP counts measure location \
         detection only — a heuristic match landing on an unseen mark's box. A trained detector's go case \
         rests on these legs (and the hard known variants), never on the easy set, where the badge F1 is \
         already 1.0000 at threshold 0.95 (P2-040) and a trained model cannot beat 1.0.\n\
         - Rotation breaks NCC orientation, halved opacity blends the mark into the background, occlusion \
         destroys the pixel-exact match, and up-scales are clamped to the canvas fit (see \
         `scripts/logo_dataset_gen.py`): the hard legs measure how far the shipped heuristics degrade \
         where a learned detector would have headroom.\n\
         - This set proves the pipeline on synthetic marks, not real logos — transfer to real-world logos \
         needs real-logo validation, which this spike cannot do (ADR-0104).\n",
    );
    out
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
    let (samples, positives, negatives) = collect_overlay_samples(&config)?;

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

/// Collect the overlay samples once: the ground-truth box of
/// every overlay text fixture (positive) and every scene-text
/// fixture (negative), classified at the configured threshold.
/// Returns (samples, positives, negatives). Shared by the
/// ablation (`--overlay`) and the tuning sweep (`--tune`) so both
/// measure the same samples.
fn collect_overlay_samples(
    config: &OverlayConfig,
) -> Result<(Vec<OverlaySample>, usize, usize), String> {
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
        samples.push(classify_fixture(&eval_dir(), fixture, true, config)?);
    }
    for fixture in &scene_manifest.fixtures {
        samples.push(classify_fixture(&scene_eval_dir(), fixture, false, config)?);
    }
    let positives = samples.iter().filter(|s| s.is_overlay).count();
    let negatives = samples.len() - positives;
    if positives == 0 || negatives == 0 {
        return Err("overlay eval needs both classes (overlay + scene fixtures)".to_string());
    }
    Ok((samples, positives, negatives))
}

/// F1 from precision/recall; 0.0 when both are 0 (no true claim
/// and no recall).
fn f1_of(precision: f64, recall: f64) -> f64 {
    if precision + recall == 0.0 {
        0.0
    } else {
        2.0 * precision * recall / (precision + recall)
    }
}

/// One badge sweep row: P/R/F1 at one grid threshold.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BadgeRow {
    threshold: f32,
    tp: u32,
    fp: u32,
    fn_: u32,
}

impl BadgeRow {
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
        f1_of(self.precision(), self.recall())
    }
}

/// Recommend one threshold from a sweep: the max-F1 threshold
/// nearest the configured value (least change from the shipped
/// default among equally-good options); a distance tie goes to
/// the lower threshold. `candidates` are the tunable grid points
/// only — the caller excludes degenerate endpoints (the overlay
/// 0.00/1.00). Returns (threshold, f1).
fn recommend_threshold(candidates: &[(f32, f64)], configured: f32) -> (f32, f64) {
    assert!(!candidates.is_empty(), "sweep grid is non-empty");
    let best_f1 = candidates
        .iter()
        .map(|(_, f1)| *f1)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut best: Option<(f32, f64)> = None;
    for (threshold, f1) in candidates {
        if *f1 != best_f1 {
            continue;
        }
        let replace = match best {
            None => true,
            Some((best_t, _)) => {
                let d = (*threshold - configured).abs();
                let best_d = (best_t - configured).abs();
                d < best_d || (d == best_d && *threshold < best_t)
            }
        };
        if replace {
            best = Some((*threshold, *f1));
        }
    }
    best.expect("at least one candidate achieves the best F1")
}

/// Score one marked fixture at a sweep threshold: drop matches
/// whose effective score is below the threshold first (the
/// matcher's keep rule, applied here to the floor run's matches),
/// then score exactly like the baseline.
fn score_marked_fixture_at(
    kind: &str,
    own_template: &str,
    matches: &[ScoredMatch<'_>],
    threshold: f32,
) -> (bool, u32) {
    let kept: Vec<ScoredMatch<'_>> = matches
        .iter()
        .copied()
        .filter(|m| m.effective >= threshold)
        .collect();
    score_marked_fixture(kind, own_template, &kept)
}

/// One fixture's floor-run matches, kept for the badge sweep.
struct BadgeFixtureRun {
    kind: String,
    template: String,
    bbox: EvalBox,
    matches: Vec<detag_engine::detect::Match>,
}

/// Badge P/R/F1 per grid threshold, scored from the floor runs:
/// for each threshold, every fixture is scored with only the
/// matches at/above that threshold (the matcher's keep rule), and
/// clean fixtures contribute one FP per surviving match. Grid
/// thresholds are integer hundredths (50..=95 step 5) so the
/// configured 0.80 row is exactly the pack's threshold, not a
/// float-accumulated neighbour.
fn badge_sweep(
    fixtures: &[BadgeFixtureRun],
    clean: &[Vec<detag_engine::detect::Match>],
) -> Vec<BadgeRow> {
    let mut rows = Vec::with_capacity(BADGE_GRID_STEPS);
    for i in 0..BADGE_GRID_STEPS {
        let threshold = (50 + 5 * i) as f32 / 100.0;
        let mut counts = EvalCounts {
            badge_fixtures: 0,
            tp: 0,
            fp: 0,
            fn_: 0,
        };
        for fixture in fixtures {
            let scored: Vec<ScoredMatch<'_>> = fixture
                .matches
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
                        effective: m.score + m.prior_boost,
                    }
                })
                .collect();
            let (tp, fp) =
                score_marked_fixture_at(&fixture.kind, &fixture.template, &scored, threshold);
            if fixture.kind == "badge" {
                counts.badge_fixtures += 1;
                counts.tp += u32::from(tp);
                if !tp {
                    counts.fn_ += 1;
                }
            }
            counts.fp += fp;
        }
        for matches in clean {
            counts.fp += matches
                .iter()
                .filter(|m| m.score + m.prior_boost >= threshold)
                .count() as u32;
        }
        rows.push(BadgeRow {
            threshold,
            tp: counts.tp,
            fp: counts.fp,
            fn_: counts.fn_,
        });
    }
    rows
}

/// Overlay P/R/F1 per grid threshold for one score curve: the
/// samples are classified once and each threshold only re-decides
/// `score >= threshold`. Returns (threshold, row) pairs; grid
/// thresholds are integer hundredths (0..=100 step 5).
fn overlay_sweep(
    samples: &[OverlaySample],
    score_of: impl Fn(&OverlaySample) -> f32,
) -> Vec<(f32, AblationRow)> {
    let mut rows = Vec::with_capacity(OVERLAY_GRID_STEPS);
    for i in 0..OVERLAY_GRID_STEPS {
        let threshold = (5 * i) as f32 / 100.0;
        let mut row = AblationRow::new("sweep");
        for sample in samples {
            row.add(sample.is_overlay, score_of(sample) >= threshold);
        }
        rows.push((threshold, row));
    }
    rows
}

/// The P2-027 calibration decision boundary (the raw NCC score at
/// which the calibrated probability is 0.5), read best-effort
/// from the committed `calibration.json`. `None` when the file is
/// missing or unparsable — the sweep does not need it, so a bad
/// file must not fail the tune run (`just calibrate-check` is
/// the guard for that file).
fn calibration_boundary() -> Option<f64> {
    #[derive(Debug, Deserialize)]
    struct CalibrationFile {
        calibration: CalibrationParams,
    }
    #[derive(Debug, Deserialize)]
    struct CalibrationParams {
        slope: f64,
        intercept: f64,
    }
    let text = fs::read_to_string(eval_dir().join("calibration.json")).ok()?;
    let file: CalibrationFile = serde_json::from_str(&text).ok()?;
    if file.calibration.slope == 0.0 {
        return None;
    }
    Some(-file.calibration.intercept / file.calibration.slope)
}

/// Threshold tuning harness (P2-040, ADR-0103): one badge floor
/// run + one overlay classify pass, then P/R/F1 per grid
/// threshold for the badge NCC threshold and for the overlay
/// threshold (combined score and combined-without-position).
/// Measures only — no threshold is changed by this tool.
fn run_tune(json: bool) -> Result<String, String> {
    let settings = Settings::load().map_err(|e| format!("load settings: {e}"))?;
    let pack_dir = repo_root().join("templates").join("prod");
    let pack = TemplatePack::load_pinned(&pack_dir, settings.template_pack_version)
        .map_err(|e| format!("load prod pack: {e}"))?;
    let manifest_text = fs::read_to_string(eval_dir().join("manifest.json"))
        .map_err(|e| format!("read eval manifest: {e}"))?;
    let manifest: EvalManifest =
        serde_json::from_str(&manifest_text).map_err(|e| format!("parse eval manifest: {e}"))?;
    let priors = PositionPriors::default();

    // The configured badge threshold: every badge template in the
    // pack must agree on one, else the sweep has no single
    // configured value to compare against.
    let mut badge_thresholds: Vec<f32> = pack
        .templates
        .iter()
        .filter(|t| matches!(t.kind, TemplateKind::Badge))
        .map(|t| t.params.match_threshold)
        .collect();
    badge_thresholds.sort_by(f32::total_cmp);
    badge_thresholds.dedup_by(|a, b| *a == *b);
    let configured_badge = match badge_thresholds.as_slice() {
        [threshold] => *threshold,
        _ => {
            return Err(format!(
                "pack has {} distinct badge thresholds; tune needs one",
                badge_thresholds.len()
            ));
        }
    };

    // Badge: one matcher pass per fixture at the floor.
    let mut fixture_runs: Vec<BadgeFixtureRun> = Vec::new();
    for fixture in &manifest.fixtures {
        let image = load_fixture(&fixture.file)?;
        let matches = match_pack_with_threshold(&image, &pack, TOP_K, &priors, BADGE_FLOOR)
            .map_err(|e| format!("match {}: {e}", fixture.file))?;
        fixture_runs.push(BadgeFixtureRun {
            kind: fixture.kind.clone(),
            template: fixture.template.clone(),
            bbox: fixture.bbox,
            matches,
        });
    }
    let mut clean_runs: Vec<Vec<detag_engine::detect::Match>> = Vec::new();
    for clean in &manifest.clean {
        let image = load_fixture(&clean.file)?;
        let matches = match_pack_with_threshold(&image, &pack, TOP_K, &priors, BADGE_FLOOR)
            .map_err(|e| format!("match {}: {e}", clean.file))?;
        clean_runs.push(matches);
    }
    let badge_rows = badge_sweep(&fixture_runs, &clean_runs);
    let badge_candidates: Vec<(f32, f64)> =
        badge_rows.iter().map(|r| (r.threshold, r.f1())).collect();
    let (badge_recommended, badge_best_f1) =
        recommend_threshold(&badge_candidates, configured_badge);
    let badge_configured_row = badge_rows
        .iter()
        .find(|r| r.threshold == configured_badge)
        .expect("configured badge threshold is on the grid");

    // Overlay: one classify pass per fixture, two curves.
    let overlay_config =
        OverlayConfig::from_settings(&settings).map_err(|e| format!("overlay config: {e}"))?;
    let (samples, positives, negatives) = collect_overlay_samples(&overlay_config)?;
    let combined_rows = overlay_sweep(&samples, |s| s.score);
    let no_position_rows = overlay_sweep(&samples, |s| {
        (s.features.uniformity + s.features.edge_excess + s.features.contrast) / 3.0
    });
    // Tuning candidates exclude the degenerate 0.00/1.00
    // endpoints (decide everything one way).
    let combined_candidates: Vec<(f32, f64)> = combined_rows
        .iter()
        .filter(|(t, _)| *t > 0.0 && *t < 1.0)
        .map(|(t, r)| (*t, r.f1()))
        .collect();
    let no_position_candidates: Vec<(f32, f64)> = no_position_rows
        .iter()
        .filter(|(t, _)| *t > 0.0 && *t < 1.0)
        .map(|(t, r)| (*t, r.f1()))
        .collect();
    let (combined_recommended, combined_best_f1) =
        recommend_threshold(&combined_candidates, overlay_config.threshold);
    let (no_position_recommended, no_position_best_f1) =
        recommend_threshold(&no_position_candidates, overlay_config.threshold);

    let boundary = calibration_boundary();
    let total = manifest.fixtures.len() + manifest.clean.len();
    let badge_fixtures = fixture_runs.iter().filter(|f| f.kind == "badge").count();

    if json {
        return Ok(render_tune_json(
            &pack,
            total,
            badge_fixtures,
            configured_badge,
            &badge_rows,
            badge_recommended,
            badge_best_f1,
            boundary,
            overlay_config.threshold,
            positives,
            negatives,
            &combined_rows,
            combined_recommended,
            combined_best_f1,
            &no_position_rows,
            no_position_recommended,
            no_position_best_f1,
        ));
    }
    Ok(render_tune_markdown(
        &pack,
        total,
        badge_fixtures,
        configured_badge,
        &badge_rows,
        badge_recommended,
        badge_best_f1,
        badge_configured_row,
        boundary,
        overlay_config.threshold,
        positives,
        negatives,
        &combined_rows,
        combined_recommended,
        combined_best_f1,
        &no_position_rows,
        no_position_recommended,
        no_position_best_f1,
    ))
}

/// Marks for a sweep row: `configured` (the shipped threshold),
/// `recommended` (max F1 nearest configured), `best F1` (a
/// max-F1 row that is not the recommended one).
fn row_marks(threshold: f32, configured: f32, recommended: f32, best_f1: f64, f1: f64) -> String {
    let mut marks: Vec<&str> = Vec::new();
    if threshold == configured {
        marks.push("configured");
    }
    if threshold == recommended {
        marks.push("recommended");
    } else if f1 == best_f1 {
        marks.push("best F1");
    }
    marks.join(", ")
}

#[allow(clippy::too_many_arguments)]
fn render_tune_markdown(
    pack: &TemplatePack,
    total: usize,
    badge_fixtures: usize,
    configured_badge: f32,
    badge_rows: &[BadgeRow],
    badge_recommended: f32,
    badge_best_f1: f64,
    badge_configured_row: &BadgeRow,
    boundary: Option<f64>,
    overlay_threshold: f32,
    positives: usize,
    negatives: usize,
    combined_rows: &[(f32, AblationRow)],
    combined_recommended: f32,
    combined_best_f1: f64,
    no_position_rows: &[(f32, AblationRow)],
    no_position_recommended: f32,
    no_position_best_f1: f64,
) -> String {
    let mut out = String::from("# Threshold tuning (P2-040)\n\n");
    out.push_str(&format!(
        "> Generated by `pf-eval --tune` (ADR-0103) on {} . {total} fixtures ({badge_fixtures} badge, \
         {positives} overlay text positives + {negatives} scene-text negatives). The harness \
         measures only — it changes NO threshold. A threshold change is a pack/config change \
         and goes through the registry-versioning procedure.\n\n",
        pack.detector_id()
    ));
    out.push_str("## Badge NCC threshold sweep\n\n");
    out.push_str(&format!(
        "One matcher pass per fixture at a {:.2} floor (`match_pack_with_threshold`, top_k {}, \
         default priors), then one P/R/F1 row per grid threshold scored from that pass — the \
         floor run returns every match any grid threshold would return (and, where the coarse \
         gate would have dropped a peak that refines above the threshold, more), so the rows \
         measure the exact-match threshold response without re-running the matcher. TP = a \
         badge fixture whose own template matches at IoU >= 0.8; FP = every other surviving \
         match; FN = a badge fixture with no TP. Configured badge threshold {:.2} (all badge \
         templates agree).",
        BADGE_FLOOR, TOP_K, configured_badge
    ));
    match boundary {
        Some(b) => out.push_str(&format!(
            " P2-027 calibration decision boundary (calibrated p = 0.5): raw {b:.4}."
        )),
        None => out.push_str(" Calibration boundary unavailable (calibration.json unreadable)."),
    }
    out.push_str("\n\n");
    out.push_str("| threshold | TP | FP | FN | precision | recall | F1 | marks |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for row in badge_rows {
        out.push_str(&format!(
            "| {:.2} | {} | {} | {} | {:.4} | {:.4} | {:.4} | {} |\n",
            row.threshold,
            row.tp,
            row.fp,
            row.fn_,
            row.precision(),
            row.recall(),
            row.f1(),
            row_marks(
                row.threshold,
                configured_badge,
                badge_recommended,
                badge_best_f1,
                row.f1()
            )
        ));
    }
    out.push_str(&format!(
        "\nConfigured {:.2}: TP {} / FP {} / FN {} — precision {:.4}, recall {:.4}, F1 {:.4}. \
         Best F1 {:.4} at {:.2} (recommended: nearest the configured value among the max-F1 rows).\n",
        configured_badge,
        badge_configured_row.tp,
        badge_configured_row.fp,
        badge_configured_row.fn_,
        badge_configured_row.precision(),
        badge_configured_row.recall(),
        badge_configured_row.f1(),
        badge_best_f1,
        badge_recommended
    ));

    out.push_str("\n## Overlay threshold sweep\n\n");
    out.push_str(&format!(
        "One classify pass per fixture (ground-truth boxes), then one P/R/F1 row per grid \
         threshold for the combined equal-weight score and for the combined score without the \
         position prior. Configured threshold {:.2} (`PF_ENGINE_OVERLAY_THRESHOLD`). The \
         0.00/1.00 endpoints decide everything one way — they are shown for the curve shape \
         but are not tuning candidates.\n\n",
        overlay_threshold
    ));
    for (title, rows, recommended, best_f1) in [
        (
            "combined",
            combined_rows,
            combined_recommended,
            combined_best_f1,
        ),
        (
            "combined_no_position",
            no_position_rows,
            no_position_recommended,
            no_position_best_f1,
        ),
    ] {
        out.push_str(&format!("### {title}\n\n"));
        out.push_str(
            "| threshold | TP | FP | TN | FN | precision | recall | F1 | accuracy | marks |\n",
        );
        out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
        for (threshold, row) in rows {
            out.push_str(&format!(
                "| {:.2} | {} | {} | {} | {} | {:.4} | {:.4} | {:.4} | {:.4} | {} |\n",
                threshold,
                row.tp,
                row.fp,
                row.tn,
                row.fn_,
                row.precision(),
                row.recall(),
                row.f1(),
                row.accuracy(),
                row_marks(
                    *threshold,
                    overlay_threshold,
                    recommended,
                    best_f1,
                    row.f1()
                )
            ));
        }
        out.push_str(&format!(
            "\nBest F1 {:.4} at {:.2} (recommended: nearest the configured value among the max-F1 rows).\n\n",
            best_f1, recommended
        ));
    }

    out.push_str("## Notes\n\n");
    out.push_str(
        "- The badge sweep applies ONE threshold to every template (the tuning knob); the pack \
         itself keeps per-template thresholds (badge 0.80, text 0.75). The 0.80 sweep row \
         (FP 7) differs from the `just eval` baseline (FP 6) by ONE match: a `text-ai` match \
         (raw 0.8026, boost 0.05, effective 0.8526) on \
         `text-generated-with-ai-noise-blocks-corner.png` that the direct run's coarse gate \
         drops (its coarse score sits below the gate; the refine lifts it past 0.80). The \
         sweep is the more complete measurement — the floor run's kept set is a SUPERSET of \
         any direct run's — while the production matcher at a threshold can undercount by the \
         gate. The tuning conclusion is unaffected: the extra match scores 0.8526, so it \
         drops out at 0.90 anyway.\n\
         - Overlay weights are NOT fitted here (ADR-0100): four weights fitted to 64 fixtures \
         would be overfitting. Only the threshold is tuned; the weights stay equal.\n\
         - The no-position curve beats the combined curve on this set (best F1 0.9688 at 0.15 \
         vs 0.7925 at 0.35) because the placement grid is balanced across classes, so the \
         position prior carries all 16 corner scene fixtures over the threshold and cannot \
         discriminate here. That does NOT decide dropping the prior: real overlay marks ARE \
         corner/bottom biased while scene text is not (ADR-0100), and this set cannot prove \
         the prior's real-world value. Dropping it needs real-world data, not this harness.\n\
         - Text-detector thresholds (`PF_ENGINE_TEXTDET_*`) are out of scope: tuning them needs \
         a probability-map API split plus real scene-text ground truth — the synthetic rendered \
         text is not a representative DBNet tuning set.\n\
         - `recommended` = the max-F1 threshold nearest the configured value (least change from \
         the shipped default among equally-good options); a distance tie goes to the lower \
         threshold. The harness recommends; it does not apply.\n",
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn render_tune_json(
    pack: &TemplatePack,
    total: usize,
    badge_fixtures: usize,
    configured_badge: f32,
    badge_rows: &[BadgeRow],
    badge_recommended: f32,
    badge_best_f1: f64,
    boundary: Option<f64>,
    overlay_threshold: f32,
    positives: usize,
    negatives: usize,
    combined_rows: &[(f32, AblationRow)],
    combined_recommended: f32,
    combined_best_f1: f64,
    no_position_rows: &[(f32, AblationRow)],
    no_position_recommended: f32,
    no_position_best_f1: f64,
) -> String {
    let mut out = format!(
        "{{\"detector_id\":\"{}\",\"pack_version\":{},\"fixtures\":{},\"badge_fixtures\":{},\"badge\":{{\"floor\":{},\"configured\":{},\"recommended\":{},\"best_f1\":{:.4},",
        pack.detector_id(),
        pack.version,
        total,
        badge_fixtures,
        BADGE_FLOOR,
        configured_badge,
        badge_recommended,
        badge_best_f1,
    );
    match boundary {
        Some(b) => out.push_str(&format!("\"calibration_boundary\":{b:.4},")),
        None => out.push_str("\"calibration_boundary\":null,"),
    }
    out.push_str("\"rows\":[");
    for (i, row) in badge_rows.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"threshold\":{},\"tp\":{},\"fp\":{},\"fn\":{},\"precision\":{:.4},\"recall\":{:.4},\"f1\":{:.4}}}",
            row.threshold, row.tp, row.fp, row.fn_, row.precision(), row.recall(), row.f1()
        ));
    }
    out.push_str(&format!(
        "]}},\"overlay\":{{\"configured\":{},\"positives\":{},\"negatives\":{},",
        overlay_threshold, positives, negatives
    ));
    for (name, rows, recommended, best_f1) in [
        (
            "combined",
            combined_rows,
            combined_recommended,
            combined_best_f1,
        ),
        (
            "combined_no_position",
            no_position_rows,
            no_position_recommended,
            no_position_best_f1,
        ),
    ] {
        out.push_str(&format!(
            "\"{name}\":{{\"recommended\":{},\"best_f1\":{:.4},\"rows\":[",
            recommended, best_f1
        ));
        for (i, (threshold, row)) in rows.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"threshold\":{},\"tp\":{},\"fp\":{},\"tn\":{},\"fn\":{},\"precision\":{:.4},\"recall\":{:.4},\"f1\":{:.4},\"accuracy\":{:.4}}}",
                threshold, row.tp, row.fp, row.tn, row.fn_, row.precision(), row.recall(), row.f1(), row.accuracy()
            ));
        }
        out.push_str("]},");
    }
    out.pop(); // trailing comma of the last curve
    out.push_str("}}");
    out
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
            // Unfiltered scorer tests: every match survives any
            // threshold, so the effective score is irrelevant.
            effective: 1.0,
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

    fn scored_at(template: &'static str, iou: Option<f64>, effective: f32) -> ScoredMatch<'static> {
        ScoredMatch {
            template,
            iou_with_own_box: iou,
            effective,
        }
    }

    #[test]
    fn sweep_threshold_filters_by_effective_score() {
        // One own match at 0.78 (a TP at 0.75, an FP-free miss at
        // 0.80) + one wrong-template match at 0.92 (an FP at every
        // threshold that keeps it).
        let matches = [
            scored_at("badge-ai", Some(1.0), 0.78),
            scored_at("text-ai", None, 0.92),
        ];
        let (tp, fp) = score_marked_fixture_at("badge", "badge-ai", &matches, 0.75);
        assert!(tp, "0.78 >= 0.75 is a TP");
        assert_eq!(fp, 1, "the wrong-template match is an FP");
        let (tp, fp) = score_marked_fixture_at("badge", "badge-ai", &matches, 0.80);
        assert!(!tp, "0.78 < 0.80 is no TP");
        assert_eq!(fp, 1, "the 0.92 match survives as an FP");
        let (tp, fp) = score_marked_fixture_at("badge", "badge-ai", &matches, 0.95);
        assert!(!tp);
        assert_eq!(fp, 0, "nothing survives 0.95");
    }

    #[test]
    fn sweep_threshold_uses_boosted_score_not_raw() {
        // The effective score is raw + prior boost: a match whose
        // raw score is below the threshold but whose boost carries
        // it over must count (the matcher's keep rule).
        let matches = [scored_at("badge-ai", Some(1.0), 0.83)];
        let (tp, fp) = score_marked_fixture_at("badge", "badge-ai", &matches, 0.80);
        assert!(tp);
        assert_eq!(fp, 0);
    }

    #[test]
    fn badge_row_f1() {
        let row = BadgeRow {
            threshold: 0.80,
            tp: 32,
            fp: 6,
            fn_: 0,
        };
        assert!((row.precision() - 32.0 / 38.0).abs() < 1e-12);
        assert_eq!(row.recall(), 1.0);
        assert!((row.f1() - 2.0 * (32.0 / 38.0) / (32.0 / 38.0 + 1.0)).abs() < 1e-12);
        let empty = BadgeRow {
            threshold: 0.95,
            tp: 0,
            fp: 0,
            fn_: 32,
        };
        assert_eq!(empty.precision(), 1.0, "no claim made, precision 1.0");
        assert_eq!(empty.recall(), 0.0);
        assert_eq!(empty.f1(), 0.0);
    }

    #[test]
    fn recommend_picks_max_f1_nearest_configured() {
        let candidates = vec![
            (0.50f32, 0.5f64),
            (0.80f32, 0.9f64),
            (0.90f32, 1.0f64),
            (0.95f32, 1.0f64),
        ];
        // Two max-F1 rows; 0.90 is nearer the configured 0.80.
        assert_eq!(recommend_threshold(&candidates, 0.80), (0.90, 1.0));
        // Configured 0.95: the nearer max-F1 row is 0.95.
        assert_eq!(recommend_threshold(&candidates, 0.95), (0.95, 1.0));
        // A single max wins regardless of distance.
        let single = vec![(0.50f32, 0.5f64), (0.60f32, 0.9f64), (0.70f32, 0.5f64)];
        assert_eq!(recommend_threshold(&single, 0.95), (0.60, 0.9));
    }

    #[test]
    fn recommend_distance_tie_goes_lower() {
        // Max F1 at 0.25 and 0.75, configured exactly between
        // them (0.50 — all three values are exact in f32, so the
        // distances tie exactly): the lower threshold wins.
        let candidates = vec![(0.25f32, 1.0f64), (0.75f32, 1.0f64)];
        assert_eq!(recommend_threshold(&candidates, 0.50), (0.25, 1.0));
    }

    #[test]
    fn overlay_sweep_endpoints_are_degenerate() {
        // Two positives scoring 0.9/0.2, two negatives scoring
        // 0.1/0.4: at 0.00 everything is overlay (TP 2, FP 2),
        // at 1.00 nothing is (TP 0, FN 2).
        let samples = [
            OverlaySample {
                is_overlay: true,
                background: "flat-light".to_string(),
                features: OverlayFeatures {
                    uniformity: 0.0,
                    edge_excess: 0.0,
                    position: 0.0,
                    contrast: 0.0,
                },
                score: 0.9,
            },
            OverlaySample {
                is_overlay: true,
                background: "flat-light".to_string(),
                features: OverlayFeatures {
                    uniformity: 0.0,
                    edge_excess: 0.0,
                    position: 0.0,
                    contrast: 0.0,
                },
                score: 0.2,
            },
            OverlaySample {
                is_overlay: false,
                background: "flat-light".to_string(),
                features: OverlayFeatures {
                    uniformity: 0.0,
                    edge_excess: 0.0,
                    position: 0.0,
                    contrast: 0.0,
                },
                score: 0.1,
            },
            OverlaySample {
                is_overlay: false,
                background: "flat-light".to_string(),
                features: OverlayFeatures {
                    uniformity: 0.0,
                    edge_excess: 0.0,
                    position: 0.0,
                    contrast: 0.0,
                },
                score: 0.4,
            },
        ];
        let rows = overlay_sweep(&samples, |s| s.score);
        assert_eq!(rows.len(), OVERLAY_GRID_STEPS);
        let (t0, first) = &rows[0];
        assert_eq!(*t0, 0.0);
        assert_eq!((first.tp, first.fp, first.tn, first.fn_), (2, 2, 0, 0));
        let (t_last, last) = &rows[rows.len() - 1];
        assert_eq!(*t_last, 1.0);
        assert_eq!((last.tp, last.fp, last.tn, last.fn_), (0, 0, 2, 2));
        // At 0.30: the 0.9 positive and the 0.4 negative cross.
        let (_, mid) = &rows[6];
        assert_eq!((mid.tp, mid.fp, mid.tn, mid.fn_), (1, 1, 1, 1));
    }

    #[test]
    fn row_marks_label_configured_recommended_best() {
        assert_eq!(row_marks(0.80, 0.80, 0.90, 1.0, 0.9), "configured");
        assert_eq!(row_marks(0.90, 0.80, 0.90, 1.0, 1.0), "recommended");
        assert_eq!(row_marks(0.95, 0.80, 0.90, 1.0, 1.0), "best F1");
        assert_eq!(row_marks(0.50, 0.80, 0.90, 1.0, 0.5), "");
        // One row can be both configured and recommended.
        assert_eq!(
            row_marks(0.80, 0.80, 0.80, 0.9, 0.9),
            "configured, recommended"
        );
    }

    fn logo_match(template: &str, x: u32, y: u32, w: u32, h: u32) -> detag_engine::detect::Match {
        detag_engine::detect::Match {
            template: template.to_string(),
            kind: detag_engine::template_pack::TemplateKind::Badge,
            score: 0.9,
            scale: 1.0,
            bbox: detag_engine::spaces::Box2 {
                x,
                y,
                width: w,
                height: h,
                _space: std::marker::PhantomData,
            },
            prior_boost: 0.0,
        }
    }

    #[test]
    fn logo_any_template_at_iou_is_tp() {
        // A novel logo has no own template: a WRONG-template match
        // that still lands on the box is a location detection, so a TP.
        let gt = EvalBox {
            x: 312,
            y: 322,
            w: 480,
            h: 120,
        };
        let (tp, fp) =
            score_logo_fixture(gt, &[logo_match("badge-ai-generated", 312, 322, 480, 120)]);
        assert!(tp);
        assert_eq!(fp, 0);
    }

    #[test]
    fn logo_match_below_iou_is_fp_not_tp() {
        // Same template, box shifted so IoU < 0.8: a claimed
        // detection that fails the bar is an FP, not a TP.
        let gt = EvalBox {
            x: 312,
            y: 322,
            w: 480,
            h: 120,
        };
        let (tp, fp) =
            score_logo_fixture(gt, &[logo_match("badge-ai-generated", 512, 322, 480, 120)]);
        assert!(!tp);
        assert_eq!(fp, 1);
    }

    #[test]
    fn logo_second_match_on_box_is_fp() {
        // Two matches on the box: the first is the TP, the second
        // a duplicate claim, so an FP.
        let gt = EvalBox {
            x: 312,
            y: 322,
            w: 480,
            h: 120,
        };
        let (tp, fp) = score_logo_fixture(
            gt,
            &[
                logo_match("badge-ai-generated", 312, 322, 480, 120),
                logo_match("badge-ai", 312, 322, 160, 120),
            ],
        );
        assert!(tp);
        assert_eq!(fp, 1);
    }

    #[test]
    fn logo_no_match_is_fn() {
        let gt = EvalBox {
            x: 312,
            y: 322,
            w: 480,
            h: 120,
        };
        let (tp, fp) = score_logo_fixture(gt, &[]);
        assert!(!tp);
        assert_eq!(fp, 0);
    }

    #[test]
    fn logo_counts_math() {
        let counts = LogoCounts {
            marked: 64,
            tp: 60,
            fp: 4,
            fn_: 4,
        };
        assert!((counts.precision() - 60.0 / 64.0).abs() < 1e-12);
        assert!((counts.recall() - 60.0 / 64.0).abs() < 1e-12);
        assert!((counts.f1() - 60.0 / 64.0).abs() < 1e-12);
        let empty = LogoCounts::default();
        assert_eq!(empty.precision(), 1.0, "no claim made, precision 1.0");
        assert_eq!(empty.recall(), 0.0);
        assert_eq!(empty.f1(), 0.0);
    }

    #[test]
    fn logo_counts_for_keeps_first_seen_order() {
        let mut rows: Vec<(String, LogoCounts)> = Vec::new();
        counts_for(&mut rows, "known/plain").marked += 1;
        counts_for(&mut rows, "novel/plain").marked += 1;
        counts_for(&mut rows, "known/plain").marked += 1;
        assert_eq!(
            rows.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["known/plain", "novel/plain"]
        );
        assert_eq!(rows[0].1.marked, 2);
        assert_eq!(rows[1].1.marked, 1);
    }
}
