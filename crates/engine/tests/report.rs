//! Quality report schema snapshots (P2-075, ADR-0137): the
//! `QualityReport` JSON, pinned with insta — a changed snapshot
//! is reviewed like a code change (see
//! `05-QUALITY/01-test-strategy.md`, "Snapshot testing").
//!
//! What is snapshotted here:
//! * `report_full_jpeg` — hand-built: every optional field
//!   populated (JPEG output, gate `pass`, encode block, one
//!   template region) with the policy §5 example values, so the
//!   snapshot pins the complete serialization shape.
//! * `report_minimal_png` — hand-built: PNG output (no
//!   JPEG-only fields), no gate yet, empty regions — the empty
//!   result is a real outcome (FR-D-04), not an error, and the
//!   snapshot pins which fields are skipped when absent.
//! * `report_fully_masked` — hand-built: the P2-073 edge case in
//!   report form — the metrics are `None` (skipped, never a
//!   vacuous perfect score), everything else present.
//!
//! All values are fixtures, so the snapshots are deterministic —
//! nothing here is measured (the report carries no timings).

use detag_engine::region::RegionKind;
use detag_engine::report::{
    GateVerdict, QualityReport, ReportEncode, ReportInput, ReportMetrics, ReportModels,
    ReportOutput, ReportRegion, ENGINE_VERSION, REPORT_DETECTOR_LABEL, REPORT_INPAINTER_LABEL,
    REPORT_SCHEMA_VERSION,
};

fn models() -> ReportModels {
    ReportModels {
        detector: REPORT_DETECTOR_LABEL.to_string(),
        inpainter: REPORT_INPAINTER_LABEL.to_string(),
        // P2-087: the pack stamp rides in every snapshot report.
        template_pack: Some("template-pack-prod-1".to_string()),
    }
}

fn full_jpeg() -> QualityReport {
    QualityReport::new(
        models(),
        ReportInput {
            format: "jpeg".to_string(),
            width: 4032,
            height: 3024,
            icc: true,
        },
        ReportOutput {
            format: "jpeg".to_string(),
            width: 4032,
            height: 3024,
            jpeg_quality: Some(95),
        },
        ReportMetrics {
            ssim_unmasked: Some(0.991),
            psnr_unmasked_db: Some(41.2),
            lpips_unmasked: None,
            gate: Some(GateVerdict::Pass),
            gate_reasons: vec![],
        },
        ReportEncode {
            color_mode: Some("444".to_string()),
            estimated_source_q: Some(92),
        },
        vec![ReportRegion {
            id: 1,
            kind: RegionKind::Template,
            confidence: 0.94,
            pixels: 18234,
        }],
        false,
        0,
    )
}

#[test]
fn report_full_jpeg() {
    let report = full_jpeg();
    assert_eq!(report.schema_version, REPORT_SCHEMA_VERSION);
    assert_eq!(report.engine_version, ENGINE_VERSION);
    report.validate().expect("fixture report is valid");
    insta::assert_json_snapshot!(report.to_json());
}

#[test]
fn report_minimal_png() {
    let report = QualityReport::new(
        models(),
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
        ReportMetrics {
            ssim_unmasked: Some(0.999),
            psnr_unmasked_db: Some(61.14),
            lpips_unmasked: None,
            gate: None,
            gate_reasons: vec![],
        },
        ReportEncode {
            color_mode: None,
            estimated_source_q: None,
        },
        vec![],
        false,
        42,
    );
    report.validate().expect("fixture report is valid");
    insta::assert_json_snapshot!(report.to_json());
}

#[test]
fn report_fully_masked() {
    let mut report = full_jpeg();
    report.metrics = ReportMetrics {
        ssim_unmasked: None,
        psnr_unmasked_db: None,
        lpips_unmasked: None,
        gate: None,
        gate_reasons: vec![],
    };
    report.validate().expect("fully-masked report is valid");
    insta::assert_json_snapshot!(report.to_json());
}
