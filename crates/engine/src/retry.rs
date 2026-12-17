//! detag-engine::retry — the quality-policy §4 auto-retry (P2-077, ADR-0139,
//! FR-J-08, FR-D-02).
//!
//! The gate flow, as a pure policy over measured attempts: the first
//! attempt's metrics go through the P2-076 gate; a pass is the
//! outcome. A fail retries ONCE with the stronger plan — hi-res
//! tiled LaMa + wider feather + color-match pass (the
//! [`crate::hires::retry_plan`] decision, executed by
//! [`crate::hires::run_hires`]) — and the retry is re-gated: a
//! pass is a pass with the report noting `"retried"`, a second
//! fail is `quality_failed` with the report attached and the gate
//! reasons as the user-facing explanation. Never silently degrade
//! (policy §1.4 / §8).
//!
//! This module is the decision, not the execution: the caller runs
//! each attempt and measures it ([`crate::metrics::masked_metrics`]
//! composes input/output/mask into the complement pair this
//! module gates on), and passes the attempt in. The retry itself
//! arrives as a closure that runs only when the first gate fails —
//! a passing first attempt never pays for the stronger plan. No
//! production caller yet: the P2-052 facade owns wiring this into
//! the pipeline (the P2-048/P2-049 precedent); P2-078 persists the
//! report this flow produces.
//!
//! The once-only rule is enforced two ways: [`run_with_retry`]
//! calls the retry closure at most once per call, and the
//! `already_retried` flag lets the caller (which owns the report's
//! `retried` flag) refuse a second retry outright — a failed gate
//! on an already-retried job goes straight to `quality_failed`
//! without running the plan again.
//!
//! Deterministic (FR-D-06): pure function of the attempts' measured
//! metrics — no RNG, no clock, no I/O. The same attempts always
//! produce the same outcome.

use image::RgbImage;

use crate::gate::{evaluate, GateOutcome, GateReason};
use crate::metrics::MaskedMetrics;
use crate::report::GateVerdict;

/// One attempt at the job: the output image plus its measured
/// complement metrics (P2-073). The metrics are the attempt's
/// truth — the gate reads them, never the image.
#[derive(Debug, Clone, PartialEq)]
pub struct Attempt {
    /// The attempt's output image (original size — policy §1.2).
    pub image: RgbImage,
    /// The attempt's complement metrics, measured against the
    /// input on the unmasked pixels.
    pub metrics: MaskedMetrics,
}

/// The outcome of the §4 gate flow for one job.
#[derive(Debug, Clone, PartialEq)]
pub enum RetryOutcome {
    /// The first attempt passed the gate. No retry ran; the
    /// report's `retried` stays false.
    Passed {
        /// The winning output image.
        image: RgbImage,
        /// The winning attempt's metrics.
        metrics: MaskedMetrics,
    },
    /// The first attempt failed the gate and the single retry
    /// passed it. The report's `retried` is true.
    PassedAfterRetry {
        /// The winning (retry) output image.
        image: RgbImage,
        /// The winning (retry) attempt's metrics.
        metrics: MaskedMetrics,
    },
    /// The gate failed and no retry is left: either the retry
    /// ran and failed again, or the job was already retried.
    /// The caller fails the job as `quality_failed` with the
    /// report attached — [`Self::reasons`] is the user-facing
    /// explanation, and the output is NOT delivered by default
    /// (policy §4).
    QualityFailed {
        /// The last attempt's output image (the retry's when a
        /// retry ran, the first attempt's otherwise). Carried
        /// for the report/audit trail, never delivered.
        image: RgbImage,
        /// The last attempt's metrics.
        metrics: MaskedMetrics,
        /// Every reason the last gate run failed (P2-076).
        reasons: Vec<GateReason>,
        /// True when the retry ran in this call (the job's one
        /// retry was spent here); false when the job arrived
        /// already retried and no retry ran. The caller ORs
        /// this into the report's `retried` flag.
        retried: bool,
    },
}

impl RetryOutcome {
    /// True exactly when a retry ran in this call — the value
    /// the caller ORs into the report's `retried` flag. True
    /// for [`RetryOutcome::PassedAfterRetry`] and for a
    /// [`RetryOutcome::QualityFailed`] reached after a retry;
    /// false for [`RetryOutcome::Passed`] and for a
    /// `QualityFailed` on an already-retried job (no retry ran
    /// in this call — the flag was already true from the
    /// earlier call, so ORing keeps it true).
    pub fn retried(&self) -> bool {
        match self {
            RetryOutcome::Passed { .. } => false,
            RetryOutcome::PassedAfterRetry { .. } => true,
            RetryOutcome::QualityFailed { retried, .. } => *retried,
        }
    }

    /// The gate verdict of the winning (or last) attempt:
    /// [`GateVerdict::Pass`] for both pass variants,
    /// [`GateVerdict::Fail`] for `quality_failed`.
    pub fn verdict(&self) -> GateVerdict {
        match self {
            RetryOutcome::Passed { .. } | RetryOutcome::PassedAfterRetry { .. } => {
                GateVerdict::Pass
            }
            RetryOutcome::QualityFailed { .. } => GateVerdict::Fail,
        }
    }

    /// The winning (or last) attempt's metrics.
    pub fn metrics(&self) -> &MaskedMetrics {
        match self {
            RetryOutcome::Passed { metrics, .. }
            | RetryOutcome::PassedAfterRetry { metrics, .. }
            | RetryOutcome::QualityFailed { metrics, .. } => metrics,
        }
    }

    /// The winning (or last) attempt's output image.
    pub fn image(&self) -> &RgbImage {
        match self {
            RetryOutcome::Passed { image, .. }
            | RetryOutcome::PassedAfterRetry { image, .. }
            | RetryOutcome::QualityFailed { image, .. } => image,
        }
    }

    /// Every reason the last gate run failed; empty unless the
    /// outcome is `quality_failed`.
    pub fn reasons(&self) -> &[GateReason] {
        match self {
            RetryOutcome::QualityFailed { reasons, .. } => reasons,
            _ => &[],
        }
    }

    /// The winning (or last) attempt, as plain data — for the
    /// caller that only needs the image + metrics.
    pub fn into_attempt(self) -> Attempt {
        match self {
            RetryOutcome::Passed { image, metrics }
            | RetryOutcome::PassedAfterRetry { image, metrics }
            | RetryOutcome::QualityFailed { image, metrics, .. } => Attempt { image, metrics },
        }
    }
}

/// Run the quality-policy §4 gate flow over measured attempts.
///
/// `first` is the first attempt, already run and measured.
/// `already_retried` is true when a previous call already spent
/// the job's one retry (the caller reads it off the report's
/// `retried` flag). `retry` builds the stronger attempt — the
/// [`crate::hires::retry_plan`] plan executed through
/// [`crate::hires::run_hires`] — and runs ONLY when the first
/// gate fails and a retry is still available.
///
/// Returns the outcome; a retry-closure error propagates
/// unchanged (a retry that errors is not a gate failure — the
/// caller decides whether that is a job failure or a retryable
/// infrastructure error).
pub fn run_with_retry<E>(
    first: Attempt,
    already_retried: bool,
    retry: impl FnOnce() -> Result<Attempt, E>,
) -> Result<RetryOutcome, E> {
    let first_outcome: GateOutcome =
        evaluate(first.metrics.ssim_unmasked, first.metrics.psnr_unmasked_db);
    if first_outcome.is_pass() {
        return Ok(RetryOutcome::Passed {
            image: first.image,
            metrics: first.metrics,
        });
    }
    if already_retried {
        // The policy retries once: a second failure has no
        // retry left, and the plan must not run again.
        return Ok(RetryOutcome::QualityFailed {
            image: first.image,
            metrics: first.metrics,
            reasons: first_outcome.reasons,
            retried: false,
        });
    }
    let second = retry()?;
    let second_outcome: GateOutcome = evaluate(
        second.metrics.ssim_unmasked,
        second.metrics.psnr_unmasked_db,
    );
    if second_outcome.is_pass() {
        return Ok(RetryOutcome::PassedAfterRetry {
            image: second.image,
            metrics: second.metrics,
        });
    }
    Ok(RetryOutcome::QualityFailed {
        image: second.image,
        metrics: second.metrics,
        reasons: second_outcome.reasons,
        retried: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    fn image() -> RgbImage {
        RgbImage::new(8, 8)
    }

    fn metrics(ssim: Option<f32>, psnr: Option<f32>) -> MaskedMetrics {
        MaskedMetrics {
            ssim_unmasked: ssim,
            psnr_unmasked_db: psnr,
            masked_pixels: 16,
            unmasked_pixels: 48,
            note: None,
        }
    }

    fn attempt(ssim: Option<f32>, psnr: Option<f32>) -> Attempt {
        Attempt {
            image: image(),
            metrics: metrics(ssim, psnr),
        }
    }

    /// A retry closure that must never run: panics if called, so
    /// the test fails loudly instead of silently succeeding.
    fn must_not_run() -> impl FnOnce() -> Result<Attempt, Infallible> {
        || panic!("retry must not run on this path")
    }

    #[test]
    fn first_pass_never_runs_the_retry() {
        let outcome = run_with_retry(attempt(Some(0.991), Some(41.2)), false, must_not_run())
            .expect("first pass must succeed");
        assert!(matches!(outcome, RetryOutcome::Passed { .. }));
        assert!(!outcome.retried());
        assert_eq!(outcome.verdict(), GateVerdict::Pass);
        assert!(outcome.reasons().is_empty());
        assert_eq!(outcome.metrics().ssim_unmasked, Some(0.991));
    }

    #[test]
    fn fail_then_retry_pass_reports_retried() {
        let outcome = run_with_retry(attempt(Some(0.5), Some(20.0)), false, || {
            Ok::<Attempt, Infallible>(attempt(Some(0.991), Some(41.2)))
        })
        .expect("retry pass must succeed");
        assert!(matches!(outcome, RetryOutcome::PassedAfterRetry { .. }));
        assert!(outcome.retried());
        assert_eq!(outcome.verdict(), GateVerdict::Pass);
        assert!(outcome.reasons().is_empty());
        // The winning metrics are the RETRY's, not the first's.
        assert_eq!(outcome.metrics().ssim_unmasked, Some(0.991));
        assert_eq!(outcome.metrics().psnr_unmasked_db, Some(41.2));
    }

    #[test]
    fn fail_then_retry_fail_is_quality_failed_with_reasons() {
        let outcome = run_with_retry(attempt(Some(0.5), Some(20.0)), false, || {
            Ok::<Attempt, Infallible>(attempt(Some(0.6), Some(25.0)))
        })
        .expect("second fail must still return an outcome");
        assert!(matches!(outcome, RetryOutcome::QualityFailed { .. }));
        assert!(outcome.retried());
        assert_eq!(outcome.verdict(), GateVerdict::Fail);
        assert_eq!(outcome.reasons().len(), 2, "both floors missed");
        assert!(matches!(
            outcome.reasons()[0],
            GateReason::SsimBelowFloor { .. }
        ));
        assert!(matches!(
            outcome.reasons()[1],
            GateReason::PsnrBelowFloor { .. }
        ));
        // The failed attempt is the RETRY's, not the first's.
        assert_eq!(outcome.metrics().ssim_unmasked, Some(0.6));
    }

    #[test]
    fn already_retried_skips_the_retry() {
        let outcome = run_with_retry(attempt(Some(0.5), Some(20.0)), true, must_not_run())
            .expect("already-retried fail must return an outcome");
        assert!(matches!(outcome, RetryOutcome::QualityFailed { .. }));
        // No retry ran in this call — the job's one retry was
        // already spent, so the report flag must not flip here.
        assert!(!outcome.retried());
        assert_eq!(outcome.verdict(), GateVerdict::Fail);
        assert_eq!(outcome.reasons().len(), 2);
        // The failed attempt is the FIRST's — no retry exists.
        assert_eq!(outcome.metrics().ssim_unmasked, Some(0.5));
    }

    #[test]
    fn fully_masked_fails_closed_then_quality_failed() {
        // No complement to measure: the gate fails closed, the
        // retry cannot measure either, second fail =
        // quality_failed with the missing-metric reasons.
        let outcome = run_with_retry(attempt(None, None), false, || {
            Ok::<Attempt, Infallible>(attempt(None, None))
        })
        .expect("missing metrics must still return an outcome");
        assert!(matches!(outcome, RetryOutcome::QualityFailed { .. }));
        assert_eq!(
            outcome.reasons(),
            &[GateReason::SsimMissing, GateReason::PsnrMissing,]
        );
    }

    #[test]
    fn retry_error_propagates_unchanged() {
        let err = run_with_retry(attempt(Some(0.5), Some(20.0)), false, || {
            Err::<Attempt, &str>("inpaint blew up")
        });
        assert_eq!(err, Err("inpaint blew up"));
    }

    #[test]
    fn into_attempt_returns_the_winning_attempt() {
        let outcome = run_with_retry(attempt(Some(0.5), Some(20.0)), false, || {
            Ok::<Attempt, Infallible>(attempt(Some(0.991), Some(41.2)))
        })
        .expect("retry pass must succeed");
        let won = outcome.into_attempt();
        assert_eq!(won.metrics.ssim_unmasked, Some(0.991));
        assert_eq!(won.image.dimensions(), (8, 8));
    }
}
