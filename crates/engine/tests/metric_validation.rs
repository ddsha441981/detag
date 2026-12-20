//! P2-079 (ADR-0141): metric validation suite — the gates must bite.
//!
//! Synthetic degraded outputs of the clean 512 fixture MUST fail the
//! quality gate (policy §2: gaussian SSIM >= 0.98, PSNR >= 38 dB on
//! the mask complement). The degradations are global (blur,
//! resize round-trips), scored on the empty-mask whole frame, so a
//! passing gate here would mean the floors do not detect real
//! damage. Each case pins the measured SSIM/PSNR in
//! `fixtures/metric-validation-vectors.json` (probe-measured, then
//! pinned) and asserts the gate verdict + every failure reason.
//!
//! The control legs prove the suite can pass: the identical output
//! passes, and damage confined INSIDE a mask box passes (the gate
//! reads the complement only — the P2-073 invariant — so a bad fill
//! inside the mask is invisible to the gate by design; LPIPS sees
//! it, see ADR-0141 §3). A report leg ties the failing metrics to
//! the P2-075 report: `apply_gate` fills a Fail verdict + reasons
//! and the report still validates.

use std::path::PathBuf;

use detag_core::media::MediaKind;
use detag_engine::gate::{evaluate, GateReason};
use detag_engine::intake::decode_image;
use detag_engine::metrics::{masked_metrics, MaskedMetrics, MetricsNote};
use detag_engine::report::{
    GateVerdict, QualityReport, ReportEncode, ReportInput, ReportMetrics, ReportModels,
    ReportOutput, REPORT_DETECTOR_LABEL, REPORT_INPAINTER_LABEL,
};
use image::{imageops, GrayImage, Luma};

/// SSIM pin tolerance (probe values are rounded to 4 decimals).
const SSIM_TOL: f64 = 5e-4;
/// PSNR pin tolerance in dB (probe values are rounded to 2 decimals).
const PSNR_TOL: f64 = 0.05;

fn clean() -> GrayImage {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("fixtures/images/img-512-png-clean.png");
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()));
    decode_image(&bytes, MediaKind::Png)
        .expect("fixture decodes")
        .image
        .to_luma8()
}

fn empty_mask(w: u32, h: u32) -> GrayImage {
    GrayImage::new(w, h)
}

fn box_mask(w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> GrayImage {
    let mut mask = GrayImage::new(w, h);
    for y in y0..y1 {
        for x in x0..x1 {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    mask
}

fn blur(input: &GrayImage, sigma: f32) -> GrayImage {
    imageops::blur(input, sigma)
}

fn resize_roundtrip(input: &GrayImage, scale: f32) -> GrayImage {
    let (w, h) = (input.width(), input.height());
    let (sw, sh) = (
        (w as f32 * scale).round() as u32,
        (h as f32 * scale).round() as u32,
    );
    let small = imageops::resize(input, sw, sh, imageops::FilterType::Triangle);
    imageops::resize(&small, w, h, imageops::FilterType::Triangle)
}

fn blur_in_box(input: &GrayImage, sigma: f32, x0: u32, y0: u32, x1: u32, y1: u32) -> GrayImage {
    let mut out = input.clone();
    let blurred = imageops::blur(input, sigma);
    for y in y0..y1 {
        for x in x0..x1 {
            out.put_pixel(x, y, *blurred.get_pixel(x, y));
        }
    }
    out
}

fn reason_name(reason: &GateReason) -> &'static str {
    match reason {
        GateReason::SsimBelowFloor { .. } => "ssim_below_floor",
        GateReason::PsnrBelowFloor { .. } => "psnr_below_floor",
        GateReason::SsimMissing => "ssim_missing",
        GateReason::PsnrMissing => "psnr_missing",
        GateReason::SsimNonFinite => "ssim_non_finite",
        GateReason::PsnrNonFinite => "psnr_non_finite",
    }
}

fn expected_f64(value: &serde_json::Value) -> f64 {
    match value {
        serde_json::Value::String(s) if s == "inf" => f64::INFINITY,
        v => v.as_f64().expect("expected number or \"inf\""),
    }
}

fn report_with(masked: &MaskedMetrics) -> QualityReport {
    let metrics = ReportMetrics::from_masked(masked);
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
fn degraded_outputs_fail_the_gate_and_match_pinned_vectors() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/metric-validation-vectors.json");
    let raw = std::fs::read_to_string(&path).expect("read metric validation vectors");
    let doc: serde_json::Value =
        serde_json::from_str(&raw).expect("parse metric validation vectors");
    let cases = doc["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 6, "vector set must not shrink silently");

    let input = clean();
    assert_eq!((input.width(), input.height()), (512, 512));

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let degradation = case["degradation"].as_str().expect("degradation");
        let (output, mask) = match degradation {
            "none" => (input.clone(), empty_mask(512, 512)),
            "blur" => (
                blur(&input, case["sigma"].as_f64().expect("sigma") as f32),
                empty_mask(512, 512),
            ),
            "resize" => (
                resize_roundtrip(&input, case["scale"].as_f64().expect("scale") as f32),
                empty_mask(512, 512),
            ),
            "blur-in-box" => {
                let b = case["box"].as_array().expect("box");
                let (x0, y0, x1, y1) = (
                    b[0].as_u64().expect("x0") as u32,
                    b[1].as_u64().expect("y0") as u32,
                    b[2].as_u64().expect("x1") as u32,
                    b[3].as_u64().expect("y1") as u32,
                );
                (
                    blur_in_box(
                        &input,
                        case["sigma"].as_f64().expect("sigma") as f32,
                        x0,
                        y0,
                        x1,
                        y1,
                    ),
                    box_mask(512, 512, x0, y0, x1, y1),
                )
            }
            other => panic!("case {name}: unknown degradation {other}"),
        };
        let masked = masked_metrics(&input, &output, &mask).expect("metrics compute");
        if degradation == "none" {
            assert_eq!(masked.note, Some(MetricsNote::EmptyMask));
        }
        let ssim = masked.ssim_unmasked.expect("ssim measured");
        let psnr = masked.psnr_unmasked_db.expect("psnr measured");

        // Pinned vectors: the measured pair must match the committed
        // values, so a silent metric change fails here first.
        let exp_ssim = expected_f64(&case["expected_ssim"]);
        let exp_psnr = expected_f64(&case["expected_psnr"]);
        assert!(
            (ssim as f64 - exp_ssim).abs() < SSIM_TOL,
            "case {name}: ssim {ssim} != pinned {exp_ssim}"
        );
        if exp_psnr.is_infinite() {
            assert_eq!(psnr, f32::INFINITY, "case {name}: MSE 0 must be +inf");
        } else {
            assert!(
                (psnr as f64 - exp_psnr).abs() < PSNR_TOL,
                "case {name}: psnr {psnr} != pinned {exp_psnr}"
            );
        }

        // The gate verdict + every reason must match the pin.
        let outcome = evaluate(Some(ssim), Some(psnr));
        let exp_gate = case["gate"].as_str().expect("gate");
        match exp_gate {
            "pass" => {
                assert!(outcome.is_pass(), "case {name} must pass the gate");
                assert!(outcome.reasons.is_empty());
            }
            "fail" => {
                assert!(!outcome.is_pass(), "case {name} must FAIL the gate");
                let mut got: Vec<&str> = outcome.reasons.iter().map(reason_name).collect();
                got.sort_unstable();
                let mut exp: Vec<&str> = case["reasons"]
                    .as_array()
                    .expect("reasons")
                    .iter()
                    .map(|r| r.as_str().expect("reason"))
                    .collect();
                exp.sort_unstable();
                assert_eq!(got, exp, "case {name}: gate reasons differ");
            }
            other => panic!("case {name}: unknown gate {other}"),
        }

        // Report leg: the failing metrics fill a Fail verdict +
        // reasons on the report, and the report still validates.
        let mut report = report_with(&masked);
        report.metrics.apply_gate();
        assert_eq!(
            report.metrics.gate,
            Some(if exp_gate == "pass" {
                GateVerdict::Pass
            } else {
                GateVerdict::Fail
            }),
            "case {name}: report gate verdict"
        );
        assert!(
            report.validate().is_ok(),
            "case {name}: gated report validates"
        );
    }
}
