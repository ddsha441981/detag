//! `pf-eval` end-to-end (P2-028, ADR-0092): the binary runs against
//! the pinned prod pack + the P2-026 eval fixtures and reports the
//! measured baseline — TP 32 / FP 6 / FN 0, precision 0.8421, recall
//! 1.0000 (deterministic matcher, fixed seeds). If the pack changes,
//! these numbers change with it — that is the point of the eval —
//! and the upgrade ticket updates them (guide
//! `docs/03-ARCHITECTURE/09-template-registry-versioning.md` §3).

use std::process::Command;

#[test]
fn eval_reports_baseline() {
    let output = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .output()
        .expect("run pf-eval");
    assert!(
        output.status.success(),
        "pf-eval failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("eval OK: template-pack-prod-1 (68 fixtures: 32 badge, 4 clean)"),
        "unexpected summary: {stdout}"
    );
    assert!(
        stdout.contains("TP 32 / FP 6 / FN 0"),
        "unexpected counts: {stdout}"
    );
    assert!(
        stdout.contains("precision 0.8421, recall 1.0000"),
        "unexpected P/R: {stdout}"
    );
}

#[test]
fn eval_json_is_machine_readable() {
    let output = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .arg("--json")
        .output()
        .expect("run pf-eval --json");
    assert!(
        output.status.success(),
        "pf-eval --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("pf-eval --json prints one JSON object");
    assert_eq!(value["detector_id"], "template-pack-prod-1");
    assert_eq!(value["pack_version"], 1);
    assert_eq!(value["fixtures"], 68);
    assert_eq!(value["badge_fixtures"], 32);
    assert_eq!(value["tp"], 32);
    assert_eq!(value["fp"], 6);
    assert_eq!(value["fn"], 0);
    assert!((value["precision"].as_f64().unwrap() - 0.8421).abs() < 1e-4);
    assert!((value["recall"].as_f64().unwrap() - 1.0).abs() < 1e-12);
}

#[test]
fn eval_wrong_args_exit_2() {
    let status = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .arg("--nope")
        .status()
        .expect("run pf-eval --nope");
    assert_eq!(status.code(), Some(2));
}
