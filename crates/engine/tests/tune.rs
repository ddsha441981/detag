//! `pf-eval --tune` end-to-end (P2-040, ADR-0103): the binary
//! sweeps the badge NCC threshold and the overlay threshold over
//! the synthetic sets and reports P/R/F1 per threshold. The
//! numbers are pinned here — if the pack or the fixtures change,
//! these numbers change with them (that is the point of the
//! harness) and the tuning ticket updates them.
//!
//! The badge 0.80 row (FP 7) differs from the `just eval`
//! baseline (FP 6) by one match on purpose: the floor run finds a
//! `text-ai` match (effective 0.8526) on
//! `text-generated-with-ai-noise-blocks-corner.png` that the
//! direct run's coarse gate drops. The sweep is the more complete
//! measurement; see ADR-0103.

use std::process::Command;

#[test]
fn tune_reports_sweeps() {
    let output = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .arg("--tune")
        .output()
        .expect("run pf-eval --tune");
    assert!(
        output.status.success(),
        "pf-eval --tune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Badge sweep: configured 0.80, best F1 1.0 at 0.95.
    assert!(
        stdout.contains("| 0.80 | 32 | 7 | 0 | 0.8205 | 1.0000 | 0.9014 | configured |"),
        "unexpected badge 0.80 row: {stdout}"
    );
    assert!(
        stdout.contains("| 0.95 | 32 | 0 | 0 | 1.0000 | 1.0000 | 1.0000 | recommended |"),
        "unexpected badge 0.95 row: {stdout}"
    );
    assert!(
        stdout.contains("Best F1 1.0000 at 0.95"),
        "unexpected badge best: {stdout}"
    );
    assert!(
        stdout.contains("P2-027 calibration decision boundary (calibrated p = 0.5): raw 0.9377."),
        "unexpected calibration boundary: {stdout}"
    );
    // Overlay combined: configured 0.30, best F1 0.7925 at 0.35.
    assert!(
        stdout.contains(
            "| 0.30 | 24 | 16 | 16 | 8 | 0.6000 | 0.7500 | 0.6667 | 0.6250 | configured |"
        ),
        "unexpected combined 0.30 row: {stdout}"
    );
    assert!(
        stdout.contains(
            "| 0.35 | 21 | 0 | 32 | 11 | 1.0000 | 0.6562 | 0.7925 | 0.8281 | recommended |"
        ),
        "unexpected combined 0.35 row: {stdout}"
    );
    // Overlay combined_no_position: best F1 0.9688 at 0.15.
    assert!(
        stdout.contains(
            "| 0.15 | 31 | 1 | 31 | 1 | 0.9688 | 0.9688 | 0.9688 | 0.9688 | recommended |"
        ),
        "unexpected no-position 0.15 row: {stdout}"
    );
    assert!(
        stdout.contains("Best F1 0.9688 at 0.15"),
        "unexpected no-position best: {stdout}"
    );
}

#[test]
fn tune_json_is_machine_readable() {
    let output = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .args(["--tune", "--json"])
        .output()
        .expect("run pf-eval --tune --json");
    assert!(
        output.status.success(),
        "pf-eval --tune --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("pf-eval --tune --json prints one JSON object");
    assert_eq!(value["detector_id"], "template-pack-prod-1");
    assert_eq!(value["pack_version"], 1);
    assert_eq!(value["fixtures"], 68);
    assert_eq!(value["badge_fixtures"], 32);

    let badge = &value["badge"];
    assert!((badge["floor"].as_f64().unwrap() - 0.5).abs() < 1e-12);
    assert!((badge["configured"].as_f64().unwrap() - 0.8).abs() < 1e-12);
    assert!((badge["recommended"].as_f64().unwrap() - 0.95).abs() < 1e-12);
    assert!((badge["best_f1"].as_f64().unwrap() - 1.0).abs() < 1e-12);
    assert!((badge["calibration_boundary"].as_f64().unwrap() - 0.9377).abs() < 1e-4);
    let rows = badge["rows"].as_array().expect("badge rows");
    assert_eq!(rows.len(), 10);
    let row80 = rows
        .iter()
        .find(|r| (r["threshold"].as_f64().unwrap() - 0.8).abs() < 1e-12)
        .expect("0.80 row");
    assert_eq!(row80["tp"], 32);
    assert_eq!(row80["fp"], 7);
    assert_eq!(row80["fn"], 0);
    let row95 = rows
        .iter()
        .find(|r| (r["threshold"].as_f64().unwrap() - 0.95).abs() < 1e-12)
        .expect("0.95 row");
    assert_eq!(row95["fp"], 0);
    assert!((row95["f1"].as_f64().unwrap() - 1.0).abs() < 1e-12);

    let overlay = &value["overlay"];
    assert!((overlay["configured"].as_f64().unwrap() - 0.3).abs() < 1e-12);
    assert_eq!(overlay["positives"], 32);
    assert_eq!(overlay["negatives"], 32);
    let combined = &overlay["combined"];
    assert!((combined["recommended"].as_f64().unwrap() - 0.35).abs() < 1e-12);
    assert!((combined["best_f1"].as_f64().unwrap() - 0.7925).abs() < 1e-4);
    assert_eq!(combined["rows"].as_array().unwrap().len(), 21);
    let no_position = &overlay["combined_no_position"];
    assert!((no_position["recommended"].as_f64().unwrap() - 0.15).abs() < 1e-12);
    assert!((no_position["best_f1"].as_f64().unwrap() - 0.9688).abs() < 1e-4);
    assert_eq!(no_position["rows"].as_array().unwrap().len(), 21);
}

#[test]
fn tune_wrong_args_exit_2() {
    let status = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .args(["--tune", "--bogus"])
        .status()
        .expect("run pf-eval --tune --bogus");
    assert_eq!(status.code(), Some(2));
}
