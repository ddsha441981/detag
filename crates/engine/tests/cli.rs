//! pf-engine CLI tests (P2-084, ADR-0146; P2-085, ADR-0147):
//! the binary processes the badge fixture end to end (P2-084),
//! plus the P2-085 depth: exit codes (0/1/2), outputs written
//! per mode, report/detections/metadata schema, and determinism
//! (two runs, same sha256). One honest limit, stated plainly:
//! `detections.json` is NOT byte-deterministic — it carries
//! `DetectionTimings` wall-clock ms — so the dry-run determinism
//! test compares the parsed detections with timings zeroed;
//! the default-mode outputs (result/mask/report/tiles) hash
//! byte-identical.

use std::path::PathBuf;
use std::process::Command;

use detag_engine::detection_result::{DetectionResult, DetectionTimings, DETECTION_SCHEMA_VERSION};
use detag_engine::report::{GateVerdict, QualityReport, REPORT_SCHEMA_VERSION};
use detag_engine::tiles::TilePlan;
use sha2::{Digest, Sha256};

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

/// Run the binary with exactly these args (no fixture/out-dir
/// appended) — for the usage/error exit-code tests.
fn run_raw(args: &[&str]) -> std::process::Output {
    Command::new(bin_path())
        .args(args)
        .current_dir(repo_root())
        .output()
        .expect("pf-engine runs")
}

fn sha256_hex(bytes: &[u8]) -> String {
    // The encode.rs pattern: format the digest byte by byte.
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[test]
fn cli_usage_errors_exit_two() {
    // No args, unknown flag, a flag with no value, one positional.
    let cases: &[&[&str]] = &[
        &[],
        &["--nope", "in.png", "out"],
        &["--backend"],
        &["only-one-positional"],
    ];
    for args in cases {
        let output = run_raw(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args {args:?} must exit 2, got {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage: pf-engine"),
            "exit-2 prints the usage on stderr for args {args:?}"
        );
    }
}

#[test]
fn cli_help_exits_zero() {
    let output = run_raw(&["--help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("usage: pf-engine"),
        "--help prints the usage on stdout"
    );
}

#[test]
fn cli_engine_failures_exit_one() {
    // Missing input file.
    let missing = repo_root().join("does-not-exist.png");
    let out = out_dir("fail-missing");
    let output = Command::new(bin_path())
        .arg(&missing)
        .arg(&out)
        .current_dir(repo_root())
        .output()
        .expect("pf-engine runs");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("pf-engine: error:") && stderr.contains("does-not-exist.png"),
        "the failure names the missing input, got: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&out);

    // Mutually exclusive modes, unknown backend, bad integers.
    let fixture = fixture_path().to_string_lossy().into_owned();
    let out_s = out_dir("fail-flags").to_string_lossy().into_owned();
    let cases: &[&[&str]] = &[
        &["--dry-run", "--metadata-only"],
        &["--backend", "bogus"],
        &["--tile-size", "abc"],
        &["--tile-size", "2048"],
    ];
    for flags in cases {
        let mut args: Vec<&str> = flags.to_vec();
        args.push(&fixture);
        args.push(&out_s);
        let output = run_raw(&args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "flags {flags:?} must exit 1, got {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("pf-engine: error:"),
            "exit-1 carries the message on stderr for flags {flags:?}"
        );
    }
    let _ = std::fs::remove_dir_all(out_dir("fail-flags"));
}

#[test]
fn cli_metadata_only_writes_result_and_metadata() {
    let out = out_dir("meta");
    let output = run_cli(&["--metadata-only"], &out);
    assert!(
        output.status.success(),
        "pf-engine --metadata-only failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["result.png", "metadata.json"] {
        assert!(out.join(name).exists(), "{name} written");
    }
    for name in ["mask.png", "report.json", "tiles.json"] {
        assert!(!out.join(name).exists(), "metadata-only writes no {name}");
    }
    let metadata_json =
        std::fs::read_to_string(out.join("metadata.json")).expect("metadata.json reads");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_json).expect("metadata.json parses");
    // The badge fixture is a clean PNG: nothing to strip, no C2PA.
    // (exif/xmp are COUNTS of carriers dropped, not bools.)
    assert_eq!(metadata["kind"], "Png");
    assert_eq!(metadata["exif_removed"], 0);
    assert_eq!(metadata["xmp_removed"], 0);
    assert_eq!(metadata["c2pa_present"], false);
    assert_eq!(metadata["orientation_tag_removed"], false);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn cli_report_schema_fields() {
    let out = out_dir("schema");
    let output = run_cli(&[], &out);
    assert!(
        output.status.success(),
        "pf-engine failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report_json = std::fs::read_to_string(out.join("report.json")).expect("report.json reads");
    let value: serde_json::Value =
        serde_json::from_str(&report_json).expect("report.json parses as JSON");
    assert_eq!(value["schema_version"], REPORT_SCHEMA_VERSION);
    assert!(
        value["engine_version"]
            .as_str()
            .is_some_and(|v| v.starts_with("engine-")),
        "engine_version is stamped, got: {}",
        value["engine_version"]
    );
    assert_eq!(value["models"]["detector"], "dbnet-det-v2");
    // The default backend is Telea, so the report names it —
    // "lama-fp16-v1" is only the label for a LaMa run.
    assert_eq!(value["models"]["inpainter"], "telea-v1");
    assert_eq!(value["input"]["format"], "png");
    assert_eq!(value["input"]["width"], 800);
    assert_eq!(value["input"]["height"], 450);
    assert_eq!(value["output"]["width"], value["input"]["width"]);
    assert_eq!(value["output"]["height"], value["input"]["height"]);
    assert_eq!(value["metrics"]["gate"], "pass");
    assert!(value["determinism_seed"].is_u64(), "seed is stamped");
    let regions = value["regions"].as_array().expect("regions is an array");
    assert!(!regions.is_empty(), "a region was detected");
    for region in regions {
        for field in ["id", "type", "confidence", "pixels"] {
            assert!(region.get(field).is_some(), "region carries {field}");
        }
    }
    // The typed parse still validates — schema depth, not just shape.
    let report = QualityReport::from_json(&report_json).expect("report.json parses typed");
    report.validate().expect("report validates");
    assert_eq!(report.metrics.gate, Some(GateVerdict::Pass));
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn cli_default_mode_is_deterministic() {
    let out_a = out_dir("det-a");
    let out_b = out_dir("det-b");
    for out in [&out_a, &out_b] {
        let output = run_cli(&[], out);
        assert!(
            output.status.success(),
            "pf-engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for name in ["result.png", "mask.png", "report.json", "tiles.json"] {
        let a = std::fs::read(out_a.join(name)).expect("first run output reads");
        let b = std::fs::read(out_b.join(name)).expect("second run output reads");
        assert_eq!(
            sha256_hex(&a),
            sha256_hex(&b),
            "{name} differs between runs (first {a:?} vs second {b:?} hashed)"
        );
    }
    let _ = std::fs::remove_dir_all(&out_a);
    let _ = std::fs::remove_dir_all(&out_b);
}

#[test]
fn cli_dry_run_detections_deterministic_except_timings() {
    let out_a = out_dir("drydet-a");
    let out_b = out_dir("drydet-b");
    for out in [&out_a, &out_b] {
        let output = run_cli(&["--dry-run"], out);
        assert!(
            output.status.success(),
            "pf-engine --dry-run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // The mask is byte-deterministic.
    let mask_a = std::fs::read(out_a.join("mask.png")).expect("first mask reads");
    let mask_b = std::fs::read(out_b.join("mask.png")).expect("second mask reads");
    assert_eq!(sha256_hex(&mask_a), sha256_hex(&mask_b), "mask differs");
    // The detections are deterministic except the wall-clock
    // timings: parse both, zero the timings, compare the rest.
    let mut det_a = {
        let json =
            std::fs::read_to_string(out_a.join("detections.json")).expect("first detections read");
        DetectionResult::from_json(&json).expect("first detections parse")
    };
    let mut det_b = {
        let json =
            std::fs::read_to_string(out_b.join("detections.json")).expect("second detections read");
        DetectionResult::from_json(&json).expect("second detections parse")
    };
    assert_eq!(det_a.schema_version, DETECTION_SCHEMA_VERSION);
    assert!(!det_a.regions.is_empty(), "a region was detected");
    det_a.timings = DetectionTimings::default();
    det_b.timings = DetectionTimings::default();
    assert_eq!(det_a, det_b, "detections differ beyond timings");
    let _ = std::fs::remove_dir_all(&out_a);
    let _ = std::fs::remove_dir_all(&out_b);
}
