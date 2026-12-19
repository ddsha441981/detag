//! pf-engine CLI smoke (P2-084, ADR-0146): the binary processes
//! the badge fixture end to end. Exit codes, determinism and
//! report-schema depth belong to P2-085 — this file proves only
//! the AC: the CLI processes a fixture and writes its outputs.

use std::path::PathBuf;
use std::process::Command;

use detag_engine::detection_result::DetectionResult;
use detag_engine::report::{GateVerdict, QualityReport};
use detag_engine::tiles::TilePlan;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn fixture_path() -> PathBuf {
    repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
        .join("detect-eval")
        .join("badge-ai-generated-flat-light-corner.png")
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_pf-engine"))
}

fn out_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("detag-p2-084-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn run_cli(args: &[&str], out: &PathBuf) -> std::process::Output {
    let mut cmd = Command::new(bin_path());
    cmd.args(args)
        .arg(fixture_path())
        .arg(out)
        .current_dir(repo_root());
    cmd.output().expect("pf-engine runs")
}

#[test]
fn cli_processes_badge_fixture() {
    let out = out_dir("full");
    let output = run_cli(&[], &out);
    assert!(
        output.status.success(),
        "pf-engine failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["result.png", "mask.png", "report.json", "tiles.json"] {
        assert!(out.join(name).exists(), "{name} written");
    }
    let report_json = std::fs::read_to_string(out.join("report.json")).expect("report.json reads");
    let report = QualityReport::from_json(&report_json).expect("report.json parses");
    report.validate().expect("report validates");
    assert_eq!(report.metrics.gate, Some(GateVerdict::Pass));
    assert!(!report.regions.is_empty(), "a region was detected");
    let tiles_json = std::fs::read_to_string(out.join("tiles.json")).expect("tiles.json reads");
    let plan: TilePlan = serde_json::from_str(&tiles_json).expect("tiles.json parses");
    assert!(!plan.tiles.is_empty(), "the tile plan covers the mask");
    assert_eq!((plan.image_width, plan.image_height), (800, 450));
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn cli_dry_run_writes_mask_and_detections() {
    let out = out_dir("dry");
    let output = run_cli(&["--dry-run"], &out);
    assert!(
        output.status.success(),
        "pf-engine --dry-run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["mask.png", "detections.json", "tiles.json"] {
        assert!(out.join(name).exists(), "{name} written");
    }
    assert!(!out.join("result.png").exists(), "dry-run writes no result");
    assert!(
        !out.join("report.json").exists(),
        "dry-run writes no report"
    );
    let detections_json =
        std::fs::read_to_string(out.join("detections.json")).expect("detections.json reads");
    let detections = DetectionResult::from_json(&detections_json).expect("detections.json parses");
    detections.validate().expect("detections validate");
    assert!(!detections.regions.is_empty(), "a region was detected");
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn cli_lama_without_models_dir_fails_closed() {
    let out = out_dir("lama");
    let output = Command::new(bin_path())
        .args(["--backend", "lama"])
        .arg(fixture_path())
        .arg(&out)
        .current_dir(repo_root())
        .env_remove("PF_ENGINE_MODELS_DIR")
        .output()
        .expect("pf-engine runs");
    assert!(
        !output.status.success(),
        "lama without a models dir must fail, not fall back to Telea"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("models dir"),
        "the error names the missing models dir, got: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&out);
}
