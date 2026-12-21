//! P2-076 integration: the gate fills the report's verdict +
//! reasons, and the gated report round-trips through the JSON
//! contract (the consumer contract for web + API).

use detag_engine::metrics::MaskedMetrics;
use detag_engine::report::{
    GateVerdict, QualityReport, ReportEncode, ReportInput, ReportMetrics, ReportModels,
    ReportOutput, REPORT_DETECTOR_LABEL, REPORT_INPAINTER_LABEL,
};

fn report_with(ssim: Option<f32>, psnr: Option<f32>) -> QualityReport {
    let metrics = ReportMetrics::from_masked(&MaskedMetrics {
        ssim_unmasked: ssim,
        psnr_unmasked_db: psnr,
        masked_pixels: 100,
        unmasked_pixels: 1000,
        note: None,
    });
    QualityReport::new(
        ReportModels {
            detector: REPORT_DETECTOR_LABEL.to_string(),
            inpainter: REPORT_INPAINTER_LABEL.to_string(),
            template_pack: None,
        },
        ReportInput {
            format: "png".to_string(),
            width: 512,
            height: 512,
            icc: false,
        },
        ReportOutput {
            format: "png".to_string(),
            width: 512,
            height: 512,
            jpeg_quality: None,
        },
        metrics,
        ReportEncode {
            color_mode: None,
            estimated_source_q: None,
        },
        vec![],
        false,
        42,
    )
}

#[test]
fn gate_fail_fills_verdict_reasons_and_json_roundtrip() {
    let mut report = report_with(Some(0.97), Some(30.0));
    assert_eq!(report.metrics.gate, None);
    report.metrics.apply_gate();
    assert_eq!(report.metrics.gate, Some(GateVerdict::Fail));
    assert_eq!(report.metrics.gate_reasons.len(), 2);
    assert!(report.validate().is_ok());
    let parsed = QualityReport::from_json(&report.to_json()).expect("gated report parses");
    assert_eq!(parsed, report);
    let value = report.to_value();
    assert_eq!(value["metrics"]["gate"], "fail");
    assert_eq!(
        value["metrics"]["gate_reasons"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn gate_pass_and_missing_metrics_fail_closed_on_the_report() {
    let mut passing = report_with(Some(0.991), Some(41.2));
    passing.metrics.apply_gate();
    assert_eq!(passing.metrics.gate, Some(GateVerdict::Pass));
    assert!(passing.metrics.gate_reasons.is_empty());
    assert!(passing.validate().is_ok());

    // Fully masked: no complement to measure — the gate fails,
    // never a vacuous pass (P2-073), and the report says why.
    let mut fully_masked = report_with(None, None);
    fully_masked.metrics.apply_gate();
    assert_eq!(fully_masked.metrics.gate, Some(GateVerdict::Fail));
    assert_eq!(fully_masked.metrics.gate_reasons.len(), 2);
    assert!(fully_masked.validate().is_ok());
}
