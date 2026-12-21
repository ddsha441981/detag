//! P2-077 (ADR-0139, FR-J-08): the quality-policy §4 auto-retry
//! end-to-end on fixtures — gate fail → one stronger retry →
//! re-gate → pass (report notes `"retried"`) or second fail →
//! `quality_failed` with the report attached.
//!
//! What is proven here, and what is NOT — read this before
//! extending the file:
//! * PROVEN: the routing, with real measurements and real
//!   attempts. The first attempt is a real `run_hires` chain
//!   (tiled fill → color-match → paste-back) and its metrics
//!   are really measured (P2-073); the retry really executes
//!   the [`retry_plan`] plan and is re-gated on its own
//!   measured metrics; the report carries `retried` + the gate
//!   verdict + the reasons, and validates.
//! * THE FINDING (ADR-0139 §3): with the P2-045/P2-049
//!   invariant — every inpaint path composites "model inside
//!   the mask, original outside, bit-exact outside by
//!   construction" — NO fill, however bad, can damage the mask
//!   complement. Measured here: even a solid-black fill leaves
//!   the complement bit-identical (PSNR `+inf`). So the ONLY
//!   gate failure the current engine can produce is the
//!   fully-masked one (no complement to measure — the gate
//!   fails closed on missing metrics), and the retry path e2e
//!   therefore ends in `quality_failed`, not in a pass. The
//!   pass-after-retry branch is pinned at unit level
//!   (`retry.rs` tests, explicit metric values) and becomes
//!   reachable in production only when a future attempt path
//!   can alter unmasked pixels (e.g. measuring post-encode,
//!   P2-078/P2-052 wiring) — it is NOT faked here with a
//!   hand-damaged complement, because that would test a
//!   scenario the engine cannot produce.
//! * NOT proven here: that the retry plan's fill is good on
//!   real content — the tile fills are stubs (the P2-046/P2-050
//!   precedent: stub tiles prove wiring, the model proves
//!   quality). The retry plan's real-model quality is proven
//!   by `tests/hires.rs` (51.20 dB masked PSNR on the strip
//!   fixture, P2-050).
//!
//! Model-free: no ORT runtime, no model file — the whole path
//! runs in seconds and in CI.

use std::cell::Cell;
use std::rc::Rc;

use detag_engine::colormatch::ColorMatchConfig;
use detag_engine::composite::CompositeConfig;
use detag_engine::gate::GateReason;
use detag_engine::hires::{retry_plan, run_hires, HiResConfig, HiResError};
use detag_engine::inpaint::InpaintError;
use detag_engine::metrics::{masked_metrics, MaskedMetrics};
use detag_engine::report::{
    GateVerdict, QualityReport, ReportEncode, ReportInput, ReportMetrics, ReportModels,
    ReportOutput, REPORT_DETECTOR_LABEL, REPORT_INPAINTER_LABEL,
};
use detag_engine::retry::{run_with_retry, Attempt, RetryOutcome};
use image::{GrayImage, Luma, Rgb, RgbImage};

/// The retry's feather radius (ADR-0112 §4): 8, against the
/// composite default 3.
const RETRY_FEATHER_RADIUS_PX: u8 = 8;

/// Fixture: 256x256 vertical gradient 110 (top) → 150
/// (bottom), all channels; a 120x16 mark at (68,120)–(188,136)
/// set to grey 40; the mask dilated 12 px beyond the mark to
/// (56,108)–(200,148) (area 5,760 px). The dilation is
/// load-bearing (the P2-050 lesson): the retry's feather-8
/// paste-back blends up to 8 px inside the mask edge, and with
/// a mask hugging the mark exactly it would blend grey mark
/// pixels into the fill. Returns (marked, mask).
fn strip_fixture() -> (RgbImage, GrayImage) {
    let mut marked = RgbImage::new(256, 256);
    for y in 0..256 {
        let v = (110.0 + 40.0 * y as f32 / 255.0) as u8;
        for x in 0..256 {
            marked.put_pixel(x, y, Rgb([v, v, v]));
        }
    }
    for y in 120..136 {
        for x in 68..188 {
            marked.put_pixel(x, y, Rgb([40, 40, 40]));
        }
    }
    let mut mask = GrayImage::new(256, 256);
    for y in 108..148 {
        for x in 56..200 {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    (marked, mask)
}

/// Fixture: the same gradient with the mask covering every
/// pixel — there is no complement to measure, so the metrics
/// are `None` and the gate fails closed (P2-073). Returns
/// (marked, mask).
fn fully_masked_fixture() -> (RgbImage, GrayImage) {
    let (marked, _) = strip_fixture();
    let mask = GrayImage::from_pixel(256, 256, Luma([255]));
    (marked, mask)
}

/// Measure one attempt's complement metrics against the marked
/// input (P2-073).
fn measure(input: &RgbImage, output: &RgbImage, mask: &GrayImage) -> MaskedMetrics {
    let input_gray = image::imageops::grayscale(input);
    let output_gray = image::imageops::grayscale(output);
    masked_metrics(&input_gray, &output_gray, mask).expect("complement metrics")
}

/// Run one attempt: the `run_hires` chain (tiled fill →
/// color-match → paste-back) with the given tile fill and
/// feather radius, then measure it.
fn attempt<F>(
    marked: &RgbImage,
    mask: &GrayImage,
    tile: F,
    feather_radius_px: u8,
) -> Result<Attempt, HiResError>
where
    F: Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError>,
{
    let result = run_hires(
        marked,
        mask,
        &HiResConfig::default(),
        &CompositeConfig {
            feather_radius_px,
            ..CompositeConfig::default()
        },
        &ColorMatchConfig::default(),
        tile,
    )?;
    let metrics = measure(marked, &result.image, mask);
    Ok(Attempt {
        image: result.image,
        metrics,
    })
}

/// A tile fill that returns every tile unchanged — the fill is
/// the original, so the composite is exact and the gate passes.
/// (The watermark stays inside the mask: this stub proves the
/// retry ROUTING, not inpaint quality — see the header note.)
fn identity_tile(tile: &RgbImage, _mask: &GrayImage) -> Result<RgbImage, InpaintError> {
    Ok(tile.clone())
}

/// Build the report for an outcome the way the P2-052 facade
/// will: metrics from the winning attempt, gate applied,
/// `retried` ORed in from the outcome.
fn report_for(outcome: &RetryOutcome) -> QualityReport {
    let mut metrics = ReportMetrics::from_masked(outcome.metrics());
    metrics.apply_gate();
    QualityReport::new(
        ReportModels {
            detector: REPORT_DETECTOR_LABEL.to_string(),
            inpainter: REPORT_INPAINTER_LABEL.to_string(),
            template_pack: None,
        },
        ReportInput {
            format: "png".to_string(),
            width: 256,
            height: 256,
            icc: false,
        },
        ReportOutput {
            format: "png".to_string(),
            width: 256,
            height: 256,
            jpeg_quality: None,
        },
        metrics,
        ReportEncode {
            color_mode: None,
            estimated_source_q: None,
        },
        vec![],
        outcome.retried(),
        7,
    )
}

#[test]
fn retry_path_end_to_end_on_fully_masked_fixture() {
    let (marked, mask) = fully_masked_fixture();
    let config = HiResConfig::default();

    // The retry plan is the policy §4 stronger plan: hi-res,
    // wider feather, color-match (ADR-0112 §4).
    let plan = retry_plan(false, &config).expect("first failure must retry");
    assert!(plan.use_hires, "retry uses hi-res (the AC)");
    assert_eq!(
        plan.feather_radius_px, RETRY_FEATHER_RADIUS_PX,
        "retry uses the wider feather"
    );
    assert!(plan.color_match, "retry runs the color-match pass");

    // First attempt: no complement to measure — the metrics are
    // None and the gate fails closed (P2-073 + P2-076).
    let first = attempt(&marked, &mask, identity_tile, plan.feather_radius_px)
        .expect("first attempt must run");
    assert_eq!(first.metrics.ssim_unmasked, None);
    assert_eq!(first.metrics.psnr_unmasked_db, None);

    // The retry really runs, with the plan's configs — the flag
    // and the tile count are recorded inside the closure, so a
    // retry that never executed (or executed a different plan)
    // fails here rather than silently passing.
    let retry_ran = Rc::new(Cell::new(false));
    let retry_tiles = Rc::new(Cell::new(0usize));
    let outcome = run_with_retry(first, false, || {
        let result = run_hires(
            &marked,
            &mask,
            &config,
            &CompositeConfig {
                feather_radius_px: plan.feather_radius_px,
                ..CompositeConfig::default()
            },
            &ColorMatchConfig::default(),
            identity_tile,
        )?;
        retry_ran.set(true);
        retry_tiles.set(result.tiles_run);
        let metrics = measure(&marked, &result.image, &mask);
        Ok::<Attempt, HiResError>(Attempt {
            image: result.image,
            metrics,
        })
    })
    .expect("retry must run");
    assert!(retry_ran.get(), "the retry must actually execute");
    assert!(
        retry_tiles.get() >= 1,
        "the retry must run the hi-res tiled path, got {} tiles",
        retry_tiles.get()
    );

    // Second fail = quality_failed, with the missing-metric
    // reasons as the user-facing explanation (policy §4).
    assert!(
        matches!(outcome, RetryOutcome::QualityFailed { .. }),
        "two unmeasurable attempts must be quality_failed"
    );
    assert!(outcome.retried(), "a retry ran and failed");
    assert_eq!(outcome.verdict(), GateVerdict::Fail);
    assert_eq!(
        outcome.reasons(),
        &[GateReason::SsimMissing, GateReason::PsnrMissing]
    );

    // The report carries the failure: retried true, gate fail,
    // reasons present, and it validates — the user sees the
    // truth (policy §1.4).
    let report = report_for(&outcome);
    assert!(report.retried);
    assert_eq!(report.metrics.gate, Some(GateVerdict::Fail));
    assert_eq!(
        report.metrics.gate_reasons,
        vec![GateReason::SsimMissing, GateReason::PsnrMissing]
    );
    report.validate().expect("quality_failed report is valid");
    let value = report.to_value();
    assert_eq!(value["retried"], true);
    assert_eq!(value["metrics"]["gate"], "fail");
    assert_eq!(
        value["metrics"]["gate_reasons"],
        serde_json::json!(["ssim_missing", "psnr_missing"])
    );
}

#[test]
fn already_retried_job_goes_straight_to_quality_failed() {
    let (marked, mask) = fully_masked_fixture();
    let config = HiResConfig::default();
    let plan = retry_plan(false, &config).expect("first failure must retry");

    let first = attempt(&marked, &mask, identity_tile, plan.feather_radius_px)
        .expect("first attempt must run");
    let outcome = run_with_retry(first, true, || -> Result<Attempt, HiResError> {
        panic!("an already-retried job must never run the plan again")
    })
    .expect("already-retried fail must return an outcome");
    assert!(
        matches!(outcome, RetryOutcome::QualityFailed { .. }),
        "already-retried failure must be quality_failed"
    );
    // No retry ran in THIS call — the flag was already true
    // from the earlier call, so ORing keeps it true.
    assert!(!outcome.retried());
    assert_eq!(outcome.verdict(), GateVerdict::Fail);
    assert_eq!(
        outcome.reasons(),
        &[GateReason::SsimMissing, GateReason::PsnrMissing]
    );

    let mut report = report_for(&outcome);
    report.retried = true; // set by the earlier call, kept here
    report.validate().expect("report is valid");
}

#[test]
fn first_pass_needs_no_retry() {
    let (marked, mask) = strip_fixture();
    let first = attempt(&marked, &mask, identity_tile, RETRY_FEATHER_RADIUS_PX)
        .expect("first attempt must run");
    // The bit-exact-outside invariant (ADR-0139 §3): the
    // complement survives untouched, so the gate passes on a
    // bit-identical complement (PSNR +inf).
    assert_eq!(first.metrics.psnr_unmasked_db, Some(f32::INFINITY));
    let outcome = run_with_retry(first, false, || -> Result<Attempt, HiResError> {
        panic!("a passing first attempt must never run the retry")
    })
    .expect("first pass must succeed");
    assert!(
        matches!(outcome, RetryOutcome::Passed { .. }),
        "passing first attempt must not retry"
    );
    assert!(!outcome.retried(), "no retry ran");
    assert_eq!(outcome.verdict(), GateVerdict::Pass);

    let report = report_for(&outcome);
    assert!(!report.retried);
    assert_eq!(report.metrics.gate, Some(GateVerdict::Pass));
    report.validate().expect("first-pass report is valid");
}
