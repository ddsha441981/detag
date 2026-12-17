//! detag-engine::gate — the quality gate (P2-076, ADR-0138, FR-D-02).
//!
//! `gate()` reads the quality policy §2 image floors from the
//! single source ([`crate::thresholds`]: SSIM >= 0.98, PSNR >=
//! 38 dB, measured on the mask complement) and returns a verdict
//! plus every failure reason — never just the first failure, so a
//! report names everything that missed. The gate evaluates the
//! metric pair only: resolution / ICC / encode floors are enforced
//! where they live (report [`crate::report::QualityReport::validate`]
//! pins output dims == input dims, the encoders pin q), not here.
//!
//! Fail-closed, the house rule: a missing metric can never pass
//! (a fully-masked image has no complement to measure — P2-073
//! reports `None`, never a vacuous perfect score), and a
//! non-finite metric can never pass either (`NaN < floor` is
//! false in Rust, so the check must be explicit, not a bare
//! comparison). PSNR `+inf` (a bit-identical complement) passes:
//! it is a real measurement, not a missing one.
//!
//! Changing a floor is an ADR + calibration rerun (P2-076 spec,
//! policy §8), never a quiet edit — the pinned-literal test in
//! `thresholds.rs` is the tripwire. No production caller yet:
//! P2-077 (auto-retry) reads the verdict, P2-078 (persistence)
//! stores the report; the P2-048/P2-049 precedent.

use serde::{Deserialize, Serialize};

use crate::report::GateVerdict;
use crate::thresholds::{PSNR_FLOOR_DB, SSIM_FLOOR};

/// Why the gate failed. Serialized snake_case, externally
/// tagged, so API consumers can match on the reason without
/// parsing prose (`{"ssim_below_floor": {"ssim": 0.97,
/// "floor": 0.98}}`, `"ssim_missing"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateReason {
    /// SSIM on the complement is below [`SSIM_FLOOR`].
    SsimBelowFloor {
        /// The measured SSIM.
        ssim: f32,
        /// The floor it missed ([`SSIM_FLOOR`]).
        floor: f32,
    },
    /// PSNR on the complement is below [`PSNR_FLOOR_DB`].
    PsnrBelowFloor {
        /// The measured PSNR in dB.
        psnr_db: f32,
        /// The floor it missed ([`PSNR_FLOOR_DB`]).
        floor: f32,
    },
    /// No SSIM was measured (fully masked — no complement to
    /// score). Fail-closed: the gate cannot pass what it cannot
    /// measure.
    SsimMissing,
    /// No PSNR was measured (fully masked — no complement to
    /// score). Fail-closed.
    PsnrMissing,
    /// SSIM is NaN or infinite — not a measurement, fail-closed.
    SsimNonFinite,
    /// PSNR is NaN — not a measurement, fail-closed. (`+inf` is
    /// a real measurement, the bit-identical complement, and
    /// passes.)
    PsnrNonFinite,
}

/// The gate outcome for one metric pair: the verdict plus every
/// failure reason (empty exactly when the verdict is [`GateVerdict::Pass`]).
#[derive(Debug, Clone, PartialEq)]
pub struct GateOutcome {
    /// [`GateVerdict::Pass`] iff every floor held.
    pub verdict: GateVerdict,
    /// Every reason the gate failed; empty on pass.
    pub reasons: Vec<GateReason>,
}

impl GateOutcome {
    /// True iff the verdict is [`GateVerdict::Pass`].
    pub fn is_pass(&self) -> bool {
        self.verdict == GateVerdict::Pass
    }
}

/// Evaluate the policy §2 image floors on the mask-complement
/// metric pair. Floors are inclusive: exactly at a floor passes.
/// Every failure is collected — a report names all of them.
pub fn evaluate(ssim_unmasked: Option<f32>, psnr_unmasked_db: Option<f32>) -> GateOutcome {
    let mut reasons = Vec::new();
    match ssim_unmasked {
        None => reasons.push(GateReason::SsimMissing),
        Some(ssim) if !ssim.is_finite() => reasons.push(GateReason::SsimNonFinite),
        Some(ssim) if ssim < SSIM_FLOOR => reasons.push(GateReason::SsimBelowFloor {
            ssim,
            floor: SSIM_FLOOR,
        }),
        Some(_) => {}
    }
    match psnr_unmasked_db {
        None => reasons.push(GateReason::PsnrMissing),
        Some(psnr) if psnr.is_nan() => reasons.push(GateReason::PsnrNonFinite),
        Some(psnr) if psnr < PSNR_FLOOR_DB => reasons.push(GateReason::PsnrBelowFloor {
            psnr_db: psnr,
            floor: PSNR_FLOOR_DB,
        }),
        Some(_) => {}
    }
    let verdict = if reasons.is_empty() {
        GateVerdict::Pass
    } else {
        GateVerdict::Fail
    };
    GateOutcome { verdict, reasons }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_above_both_floors() {
        let outcome = evaluate(Some(0.991), Some(41.2));
        assert_eq!(outcome.verdict, GateVerdict::Pass);
        assert!(outcome.reasons.is_empty());
        assert!(outcome.is_pass());
    }

    #[test]
    fn boundary_exactly_at_floors_passes() {
        // Floors are inclusive (>=): exactly 0.98 / 38.0 dB is a pass.
        let outcome = evaluate(Some(SSIM_FLOOR), Some(PSNR_FLOOR_DB));
        assert_eq!(outcome.verdict, GateVerdict::Pass);
        assert!(outcome.reasons.is_empty());
    }

    #[test]
    fn ssim_just_below_floor_fails_with_reason() {
        let outcome = evaluate(Some(0.9799), Some(41.2));
        assert_eq!(outcome.verdict, GateVerdict::Fail);
        assert!(!outcome.is_pass());
        assert_eq!(
            outcome.reasons,
            vec![GateReason::SsimBelowFloor {
                ssim: 0.9799,
                floor: SSIM_FLOOR
            }]
        );
    }

    #[test]
    fn psnr_just_below_floor_fails_with_reason() {
        let outcome = evaluate(Some(0.991), Some(37.99));
        assert_eq!(outcome.verdict, GateVerdict::Fail);
        assert_eq!(
            outcome.reasons,
            vec![GateReason::PsnrBelowFloor {
                psnr_db: 37.99,
                floor: PSNR_FLOOR_DB
            }]
        );
    }

    #[test]
    fn both_below_collects_both_reasons() {
        let outcome = evaluate(Some(0.5), Some(20.0));
        assert_eq!(outcome.verdict, GateVerdict::Fail);
        assert_eq!(outcome.reasons.len(), 2);
        assert!(matches!(
            outcome.reasons[0],
            GateReason::SsimBelowFloor { .. }
        ));
        assert!(matches!(
            outcome.reasons[1],
            GateReason::PsnrBelowFloor { .. }
        ));
    }

    #[test]
    fn missing_metrics_fail_closed() {
        // Fully masked: no complement to measure, never a vacuous pass.
        let outcome = evaluate(None, None);
        assert_eq!(outcome.verdict, GateVerdict::Fail);
        assert_eq!(
            outcome.reasons,
            vec![GateReason::SsimMissing, GateReason::PsnrMissing]
        );
        let outcome = evaluate(Some(0.991), None);
        assert_eq!(outcome.reasons, vec![GateReason::PsnrMissing]);
        let outcome = evaluate(None, Some(41.2));
        assert_eq!(outcome.reasons, vec![GateReason::SsimMissing]);
    }

    #[test]
    fn non_finite_metrics_fail_closed() {
        // NaN < floor is false in Rust: a bare comparison would
        // have passed NaN. The explicit finiteness check is the
        // whole point of these variants.
        let outcome = evaluate(Some(f32::NAN), Some(41.2));
        assert_eq!(outcome.verdict, GateVerdict::Fail);
        assert_eq!(outcome.reasons, vec![GateReason::SsimNonFinite]);
        let outcome = evaluate(Some(0.991), Some(f32::NAN));
        assert_eq!(outcome.reasons, vec![GateReason::PsnrNonFinite]);
        let outcome = evaluate(Some(f32::INFINITY), Some(41.2));
        assert_eq!(outcome.reasons, vec![GateReason::SsimNonFinite]);
    }

    #[test]
    fn infinite_psnr_passes() {
        // +inf PSNR is a real measurement: the complement is
        // bit-identical (P2-072), not a missing metric.
        let outcome = evaluate(Some(1.0), Some(f32::INFINITY));
        assert_eq!(outcome.verdict, GateVerdict::Pass);
        assert!(outcome.reasons.is_empty());
    }

    #[test]
    fn reasons_serialize_snake_case_for_api_consumers() {
        let reason = GateReason::SsimBelowFloor {
            ssim: 0.97,
            floor: SSIM_FLOOR,
        };
        let value = serde_json::to_value(&reason).expect("reason serializes");
        assert!(value.get("ssim_below_floor").is_some());
        let missing = serde_json::to_value(&GateReason::SsimMissing).expect("reason serializes");
        assert_eq!(missing, serde_json::json!("ssim_missing"));
    }
}
