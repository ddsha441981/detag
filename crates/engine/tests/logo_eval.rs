//! `pf-eval --logo` end-to-end (P2-041, ADR-0104): the binary runs
//! the shipped NCC heuristics over a generated logo-dataset subset
//! and reports P/R/F1 overall, per origin, and per leg.
//!
//! The test runs the tool over a GENERATED subset (7 fixtures), not
//! the full 524-fixture set: the full run takes ~50 min at ~6 s
//! per fixture, so it is a measurement run (`just eval-logo`), not
//! a gate — the full-set numbers are pinned in the committed
//! `docs/eval/logo-spike-p2-041.md`, the dataset bytes are pinned
//! by `just logo-dataset-check`, and this test proves the mode
//! runs end-to-end and scores correctly. The subset is built from
//! the real generator (same renders as the committed set), so the
//! plain-known leg must reproduce the easy-set result: both plain
//! known fixtures are byte-identical to `just eval` baseline
//! fixtures, which the matcher finds at IoU >= 0.8 (TP 32/32).

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

/// The subset: file names of the fixtures to keep, in manifest
/// order (the generator's order is deterministic).
const SUBSET_MARKED: [&str; 6] = [
    // known/plain — byte-identical to `just eval` baseline fixtures.
    "badge-ai-generated-plain-flat-light-corner.png",
    "badge-ai-plain-flat-dark-centre.png",
    // known hard variants.
    "badge-ai-generated-rot30-flat-light-corner.png",
    "badge-ai-occluded-flat-dark-corner.png",
    // novel/plain — no pack template exists for these styles.
    "seal-circular-plain-flat-light-corner.png",
    "ribbon-corner-plain-flat-dark-centre.png",
];

const SUBSET_CLEAN: [&str; 1] = ["clean-flat-light.png"];

fn generate_subset() -> PathBuf {
    let base = std::env::temp_dir().join(format!("logo-eval-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let full = base.join("full");
    let subset = base.join("subset");
    fs::create_dir_all(&subset).expect("create subset dir");
    let status = Command::new("python3")
        .arg(repo_root().join("scripts").join("logo_dataset_gen.py"))
        .arg("--out")
        .arg(&full)
        .status()
        .expect("run logo_dataset_gen.py");
    assert!(status.success(), "logo_dataset_gen.py failed");
    let manifest_text = fs::read_to_string(full.join("manifest.json")).expect("read full manifest");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&manifest_text).expect("parse full manifest");
    let fixtures = manifest["fixtures"]
        .as_array()
        .expect("fixtures array")
        .iter()
        .filter(|f| SUBSET_MARKED.contains(&f["file"].as_str().expect("fixture file")))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        fixtures.len(),
        SUBSET_MARKED.len(),
        "subset fixtures missing from the generated set"
    );
    let clean = manifest["clean"]
        .as_array()
        .expect("clean array")
        .iter()
        .filter(|c| SUBSET_CLEAN.contains(&c["file"].as_str().expect("clean file")))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(clean.len(), SUBSET_CLEAN.len());
    for entry in fixtures.iter().chain(clean.iter()) {
        let file = entry["file"].as_str().expect("entry file");
        fs::copy(full.join(file), subset.join(file)).expect("copy fixture png");
    }
    manifest["fixtures"] = serde_json::Value::Array(fixtures);
    manifest["clean"] = serde_json::Value::Array(clean);
    fs::write(
        subset.join("manifest.json"),
        serde_json::to_string(&manifest).expect("serialize subset manifest"),
    )
    .expect("write subset manifest");
    subset
}

#[test]
fn logo_reports_subset_numbers() {
    let subset = generate_subset();
    let output = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .args(["--logo", "--json", "--dir"])
        .arg(subset.as_os_str())
        .output()
        .expect("run pf-eval --logo --json --dir");
    assert!(
        output.status.success(),
        "pf-eval --logo failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("pf-eval --logo prints one JSON object");
    assert_eq!(value["detector_id"], "template-pack-prod-1");
    assert_eq!(value["pack_version"], 1);
    assert_eq!(value["fixtures"], 7);
    assert_eq!(value["marked"], 6);
    assert_eq!(value["clean"], 1);

    let overall = &value["overall"];
    assert_eq!(overall["marked"], 6);
    // TP + FN is the marked count by construction (one outcome each).
    assert_eq!(
        overall["tp"].as_u64().unwrap() + overall["fn"].as_u64().unwrap(),
        6
    );

    let origins = value["origins"].as_array().expect("origins array");
    let known = origins
        .iter()
        .find(|o| o["origin"] == "known")
        .expect("known origin");
    assert_eq!(known["counts"]["marked"], 4);
    let novel = origins
        .iter()
        .find(|o| o["origin"] == "novel")
        .expect("novel origin");
    assert_eq!(novel["counts"]["marked"], 2);

    let legs = value["legs"].as_array().expect("legs array");
    let plain = legs
        .iter()
        .find(|l| l["leg"] == "known/plain")
        .expect("known/plain leg");
    // Plain known fixtures are the easy set: the matcher finds
    // both, exactly as the `just eval` baseline finds 32/32.
    assert_eq!(plain["counts"]["marked"], 2);
    assert_eq!(plain["counts"]["tp"], 2);
    assert_eq!(plain["counts"]["fn"], 0);
    let novel_plain = legs
        .iter()
        .find(|l| l["leg"] == "novel/plain")
        .expect("novel/plain leg");
    assert_eq!(novel_plain["counts"]["marked"], 2);
    // Hard legs are present even when they score zero.
    assert!(legs.iter().any(|l| l["leg"] == "known/rot30"));
    assert!(legs.iter().any(|l| l["leg"] == "known/occluded"));
    let _ = fs::remove_dir_all(subset.parent().expect("subset parent"));
}

#[test]
fn logo_wrong_args_exit_2() {
    let status = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .args(["--logo", "--bogus"])
        .status()
        .expect("run pf-eval --logo --bogus");
    assert_eq!(status.code(), Some(2));
    let status = Command::new(env!("CARGO_BIN_EXE_pf-eval"))
        .args(["--logo", "--dir"])
        .status()
        .expect("run pf-eval --logo --dir");
    assert_eq!(status.code(), Some(2));
}
