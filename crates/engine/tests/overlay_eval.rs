//! P2-037 (ADR-0100): overlay-vs-scene ablation eval tests.
//!
//! `pf-eval --overlay` classifies the ground-truth box of every
//! overlay text fixture (32 positives) and every scene-text
//! fixture (32 negatives) and reports one precision/recall/F1 row
//! per heuristic alone, the combined equal-weight score, and the
//! combined score without the position prior. These tests pin the
//! measured numbers so the committed table
//! (`docs/eval/overlay-ablation-p2-037.md`) cannot drift silently:
//! if the classifier, the fixtures, or the threshold changes, the
//! numbers change with it — that is the point of the eval — and
//! the changing ticket updates them (and regenerates the table
//! with `just eval-overlay`).

use std::path::PathBuf;
use std::process::Command;

use serde::Deserialize;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn fixtures_dir() -> PathBuf {
    repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
}

#[derive(Debug, Deserialize)]
struct AblationRow {
    row: String,
    tp: u32,
    fp: u32,
    tn: u32,
    #[serde(rename = "fn")]
    fn_: u32,
    precision: f64,
    recall: f64,
    f1: f64,
    accuracy: f64,
}

#[derive(Debug, Deserialize)]
struct OverlayEvalJson {
    threshold: f64,
    positives: u32,
    negatives: u32,
    rows: Vec<AblationRow>,
    per_background: Vec<PerBackground>,
}

#[derive(Debug, Deserialize)]
struct PerBackground {
    background: String,
    correct: u32,
    total: u32,
}

fn run_overlay_json() -> OverlayEvalJson {
    let output = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .args(["--overlay", "--json"])
        .output()
        .expect("run pf-eval --overlay --json");
    assert!(
        output.status.success(),
        "pf-eval --overlay --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).expect("pf-eval --overlay --json prints one JSON object")
}

#[test]
fn overlay_eval_reports_ablation() {
    let output = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .arg("--overlay")
        .output()
        .expect("run pf-eval --overlay");
    assert!(
        output.status.success(),
        "pf-eval --overlay failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("| combined | 24 | 16 | 16 | 8 | 0.6000 | 0.7500 | 0.6667 | 0.6250 |"),
        "unexpected combined row: {stdout}"
    );
    assert!(
        stdout.contains(
            "| combined_no_position | 18 | 0 | 32 | 14 | 1.0000 | 0.5625 | 0.7200 | 0.7812 |"
        ),
        "unexpected combined_no_position row: {stdout}"
    );
    assert!(
        stdout.contains("| position | 16 | 16 | 16 | 16 | 0.5000 | 0.5000 | 0.5000 | 0.5000 |"),
        "unexpected position row: {stdout}"
    );
    assert!(
        stdout.contains("| flat-light | 12 | 16 |"),
        "unexpected per-background breakdown: {stdout}"
    );
}

#[test]
fn overlay_eval_json_is_machine_readable() {
    let value = run_overlay_json();
    assert!((value.threshold - 0.30).abs() < 1e-12);
    assert_eq!(value.positives, 32);
    assert_eq!(value.negatives, 32);
    assert_eq!(value.rows.len(), 6);
    let combined = value
        .rows
        .iter()
        .find(|r| r.row == "combined")
        .expect("combined row");
    assert_eq!(
        (combined.tp, combined.fp, combined.tn, combined.fn_),
        (24, 16, 16, 8)
    );
    assert!((combined.precision - 0.6000).abs() < 1e-4);
    assert!((combined.recall - 0.7500).abs() < 1e-4);
    assert!((combined.f1 - 0.6667).abs() < 1e-4);
    assert!((combined.accuracy - 0.6250).abs() < 1e-4);
    let flat_light = value
        .per_background
        .iter()
        .find(|b| b.background == "flat-light")
        .expect("flat-light breakdown");
    assert_eq!((flat_light.correct, flat_light.total), (12, 16));
    let noise = value
        .per_background
        .iter()
        .find(|b| b.background == "noise-blocks")
        .expect("noise-blocks breakdown");
    assert_eq!((noise.correct, noise.total), (8, 16));
}

#[derive(Debug, Deserialize)]
struct FixtureEntry {
    file: String,
    #[serde(rename = "box")]
    bbox: EvalBox,
    background: String,
    #[serde(default)]
    paired_overlay: Option<String>,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
struct EvalBox {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Debug, Deserialize)]
struct FixtureManifest {
    fixtures: Vec<FixtureEntry>,
}

/// Every scene fixture pairs 1:1 with its overlay twin: same box,
/// same background, and the paired overlay fixture exists in the
/// overlay pack (the pairing the ablation's paired comparison
/// rests on).
#[test]
fn scene_fixtures_pair_with_overlay() {
    let overlay_text =
        std::fs::read_to_string(fixtures_dir().join("detect-eval").join("manifest.json"))
            .expect("read overlay manifest");
    let overlay: FixtureManifest =
        serde_json::from_str(&overlay_text).expect("parse overlay manifest");
    let scene_text = std::fs::read_to_string(
        fixtures_dir()
            .join("detect-eval-scene")
            .join("manifest.json"),
    )
    .expect("read scene manifest");
    let scene: FixtureManifest = serde_json::from_str(&scene_text).expect("parse scene manifest");
    assert_eq!(scene.fixtures.len(), 32, "32 scene fixtures");
    for entry in &scene.fixtures {
        let paired = entry
            .paired_overlay
            .as_ref()
            .expect("scene fixture names its overlay twin");
        let twin = overlay
            .fixtures
            .iter()
            .find(|f| &f.file == paired)
            .unwrap_or_else(|| panic!("paired overlay missing: {paired}"));
        assert_eq!(twin.bbox, entry.bbox, "twin box for {}", entry.file);
        assert_eq!(
            twin.background, entry.background,
            "twin background for {}",
            entry.file
        );
    }
}

/// The committed ablation table carries the same combined-row
/// numbers the tool reports, so the table cannot drift from the
/// measurement without a test failing.
#[test]
fn committed_table_matches_tool_output() {
    let table = std::fs::read_to_string(
        repo_root()
            .join("docs")
            .join("eval")
            .join("overlay-ablation-p2-037.md"),
    )
    .expect("read committed ablation table");
    assert!(
        table.contains("| combined | 24 | 16 | 16 | 8 | 0.6000 | 0.7500 | 0.6667 | 0.6250 |"),
        "committed table combined row drifted"
    );
    assert!(
        table.contains(
            "| combined_no_position | 18 | 0 | 32 | 14 | 1.0000 | 0.5625 | 0.7200 | 0.7812 |"
        ),
        "committed table combined_no_position row drifted"
    );
}
