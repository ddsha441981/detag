//! Committed calibration data (P2-027, ADR-0091): the file loads,
//! validates, and a re-fit of its dataset reproduces its params
//! within 1e-6 — the `just calibrate-check` proof, as a test.

use detag_engine::calibration::CalibrationData;
use std::path::PathBuf;

fn calibration_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("detect-eval")
        .join("calibration.json")
}

fn load() -> CalibrationData {
    let text = std::fs::read_to_string(calibration_path()).expect("calibration.json exists");
    let data: CalibrationData = serde_json::from_str(&text).expect("calibration.json parses");
    data.validate().expect("calibration.json validates");
    data
}

#[test]
fn committed_calibration_refits_to_its_params() {
    let data = load();
    assert_eq!(data.generator, "pf-calibrate");
    assert_eq!(data.source, "synthesized");
    assert_eq!(data.kind, "all");
    assert_eq!(data.detector_id, "template-pack-prod-1");
    assert_eq!(data.matcher, "match_pack_with_priors");
    assert!(
        data.dataset.positive_count > 0,
        "the fit needs measured positives"
    );
    assert_eq!(
        data.dataset.points.len(),
        data.dataset.positive_count + data.dataset.negative_count
    );
    let refit = data.refit().expect("refit succeeds");
    assert!(
        (f64::from(refit.slope) - f64::from(data.calibration.slope)).abs() < 1e-6,
        "slope drift: refit {} vs committed {}",
        refit.slope,
        data.calibration.slope
    );
    assert!(
        (f64::from(refit.intercept) - f64::from(data.calibration.intercept)).abs() < 1e-6,
        "intercept drift: refit {} vs committed {}",
        refit.intercept,
        data.calibration.intercept
    );
}

#[test]
fn committed_calibration_is_sane() {
    let data = load();
    let c = data.calibration;
    assert!(c.slope > 0.0);
    // The decision boundary sits in the matcher's operating range:
    // below the badge threshold (0.8) it would bless sub-threshold
    // scores; above 1.0 it would accept nothing the matcher
    // returns.
    let boundary = c.decision_boundary();
    assert!(
        boundary > 0.0 && boundary < 1.2,
        "boundary {boundary} out of range"
    );
    // High scores are confidently real, low scores are not.
    assert!(c.calibrate(1.0).unwrap() > 0.5);
    assert!(c.calibrate(0.0).unwrap() < 0.5);
    // The policy accepts at (just above) the boundary: the
    // boundary itself evaluates to 0.5 within f32 rounding
    // (slope ~31 amplifies the rounding), so assert
    // approximately, not exactly.
    assert!(c.calibrate(boundary).unwrap() > 0.49);
    assert!(data.policy.accepts(c.calibrate(boundary + 0.01).unwrap()));
    // Every stored point is a raw NCC score in range.
    for p in &data.dataset.points {
        assert!(
            (-1.0..=1.2).contains(&p.score),
            "point score {} out of range",
            p.score
        );
    }
    // Positives are the fixture's own template at IoU >= 0.5:
    // fixture files are named `{template}-{background}-{placement}.png`.
    for p in data.dataset.points.iter().filter(|p| p.label) {
        assert!(p.iou.is_some_and(|v| v >= 0.5), "positive without IoU");
        assert!(
            p.fixture.starts_with(&format!("{}-", p.template)),
            "positive fixture {} is not its own template {}",
            p.fixture,
            p.template
        );
    }
}
