//! Confidence calibration (P2-027, ADR-0091): map a matcher's
//! effective score to a calibrated confidence in `[0, 1]`.
//!
//! A raw NCC score is not a probability — a 0.99 is not "99%
//! certain" and a 0.80 is not "80% certain". The calibration is a
//! logistic fit on the synthetic eval set (P2-026):
//! `calibrated = sigmoid(slope * raw_score + intercept)`.
//! The fit input is the RAW NCC score — the prior boost does
//! NOT enter it (ADR-0091): the boost is a prior, not evidence,
//! and folding it in would smear the positives (corner fixtures
//! score +0.05 over centre ones for the same pixels); the keep
//! gate already accounts for the boost (`score + prior_boost >=
//! threshold`, P2-025), so a prior-rescued match keeps its low
//! evidence-based confidence in any report. The raw `score` is
//! never inflated (ADR-0089).
//!
//! The eval set is near-separated (badge positives cluster at
//! ~0.99, almost no measured negatives at threshold), so the fit
//! is an L2-penalized logistic regression (Newton–Raphson, `f64`,
//! fixed iteration cap): the penalty applies to the SLOPE ONLY
//! (λ = 0.01, pinned — change needs an ADR) and keeps the fit
//! finite and deterministic where an unpenalized MLE would
//! diverge. Penalizing the intercept as well was tried and
//! rejected: it drags the decision boundary toward 0.5 at score
//! 0, which for scores in [0.8, 1.0] puts the boundary BELOW the
//! negatives (measured: both-params λ = 1.0 gives slope ~1.2 and
//! boundary 0.68 on overlapping synthetic data, and boundary
//! −0.76 on separated data). A single-class input fails closed
//! (no measured negative means no boundary to place — a finding
//! about the eval set, not a fit to invent). Scope is badge only
//! — text has zero measured positives via NCC (FR-D-02 assigns
//! text to the DBNet detector, P2-035); text calibration belongs
//! to P2-035.
//!
//! No report writer exists yet (the writer lands in E2.7/Phase 3,
//! the P2-023 finding): this module ships the fit, the policy and
//! the committed data, and [`Calibration::calibrate_match`] is the
//! pure function the future writer calls so a report carries raw
//! `score` + `prior_boost` + calibrated confidence.

use crate::detect::Match;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// L2 penalty strength for the logistic fit (ADR-0091): pinned
/// here, changing it needs an ADR. The penalty applies to the
/// SLOPE ONLY (never the intercept — penalizing the intercept
/// drags the decision boundary toward 0.5 at score 0, which for
/// scores in [0.8, 1.0] puts the boundary below the negatives;
/// measured on the synthetic sets: slope-only λ = 0.01 keeps
/// the boundary between the classes while a both-params λ = 1.0
/// collapses the slope to ~1.2 and the boundary to 0.68 on
/// overlapping data). Small enough to let a well-separated fit
/// discriminate (slope ~20–30 on the synthetic sets), large
/// enough to bound the fit on the near-separated eval set.
pub const CALIBRATION_LAMBDA: f64 = 0.01;

/// Newton–Raphson iteration cap: the fit always terminates.
pub const CALIBRATION_MAX_ITERATIONS: usize = 100;

/// Convergence: stop when both parameter updates are below this.
pub const CALIBRATION_TOLERANCE: f64 = 1e-10;

/// Tolerance for `calibrate-check`: re-fitting the committed
/// dataset must reproduce the committed params within this.
pub const CALIBRATION_CHECK_TOLERANCE: f64 = 1e-6;

/// Largest effective score the fit accepts: raw NCC in `[-1, 1]`
/// plus the largest prior boost (`MAX_BOOST = 0.20`, ADR-0089).
pub const MAX_EFFECTIVE_SCORE: f32 = 1.2;

/// Default accept threshold: calibrated confidence `>= 0.5` is
/// the logistic decision boundary.
pub const DEFAULT_ACCEPT_THRESHOLD: f32 = 0.5;

/// Failures of calibration construction, fitting and application.
#[derive(Debug, Error, PartialEq)]
pub enum CalibrationError {
    /// The fit needs at least one point.
    #[error("calibration fit needs at least one point, got 0")]
    Empty,
    /// A fit score must be finite.
    #[error("score must be finite, got {0}")]
    NonFiniteScore(f32),
    /// A fit score must be an effective NCC score.
    #[error("effective score must be in [-1, 1.2], got {0}")]
    ScoreOutOfRange(f32),
    /// Slope must be finite and positive (monotone: higher score
    /// means higher confidence).
    #[error("slope must be finite and > 0, got {0}")]
    Slope(f32),
    /// Intercept must be finite.
    #[error("intercept must be finite, got {0}")]
    Intercept(f32),
    /// Accept threshold must be strictly inside `(0, 1)`.
    #[error("accept threshold must be in (0, 1), got {0}")]
    AcceptThreshold(f32),
    /// The committed dataset's stored counts disagree with its
    /// points.
    #[error("dataset counts ({0} positive, {1} negative) disagree with its points")]
    CountMismatch(usize, usize),
    /// The fit needs both classes: with only positives (or only
    /// negatives) the logistic fit is degenerate — no boundary
    /// exists to place. The eval run must produce at least one
    /// measured negative (a wrong-template or clean-fixture
    /// match); if it produces none, that is a finding about the
    /// eval set, not a fit to invent.
    #[error("fit needs both classes, got only {0}")]
    SingleClass(&'static str),
    /// The penalized Hessian went singular mid-fit (all weights
    /// saturated); the fit cannot proceed deterministically.
    #[error("logistic fit failed: singular Hessian")]
    SingularHessian,
    /// The committed file's source must be `"synthesized"`.
    #[error("source must be \"synthesized\", got {0}")]
    Source(String),
}

/// A fitted logistic calibration: `calibrated =
/// sigmoid(slope * effective_score + intercept)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Calibration {
    /// Slope of the logistic curve; always `> 0`.
    pub slope: f32,
    /// Intercept of the logistic curve.
    pub intercept: f32,
}

impl Calibration {
    /// Build a calibration from fitted params, validated
    /// fail-closed (ADR-0091): finite slope `> 0`, finite
    /// intercept.
    pub fn new(slope: f32, intercept: f32) -> Result<Self, CalibrationError> {
        if !slope.is_finite() || slope <= 0.0 {
            return Err(CalibrationError::Slope(slope));
        }
        if !intercept.is_finite() {
            return Err(CalibrationError::Intercept(intercept));
        }
        Ok(Self { slope, intercept })
    }

    /// Calibrated confidence for an effective score, in `[0, 1]`.
    /// Pure `f64` sigmoid; any finite score maps (extrapolation
    /// past the fitted range saturates, it never errors).
    pub fn calibrate(&self, effective_score: f32) -> Result<f32, CalibrationError> {
        if !effective_score.is_finite() {
            return Err(CalibrationError::NonFiniteScore(effective_score));
        }
        Ok(
            sigmoid(f64::from(self.slope) * f64::from(effective_score) + f64::from(self.intercept))
                as f32,
        )
    }

    /// Calibrated confidence for a [`Match`]: the RAW score
    /// through the logistic curve — the prior boost does NOT
    /// enter the calibration (ADR-0091): the boost is a prior,
    /// not evidence, and the keep gate already accounts for it
    /// (`score + prior_boost >= threshold`, P2-025). A
    /// prior-rescued match therefore keeps its low evidence-based
    /// confidence in any report — the confidence reports the
    /// evidence strength, the boost reports the prior. The raw
    /// `score` is never inflated. Infallible for matcher output
    /// (finite by construction); a non-finite score maps to
    /// `0.5` rather than panicking (defensive: `Match` does not
    /// validate its score field).
    pub fn calibrate_match(&self, m: &Match) -> f32 {
        if !m.score.is_finite() {
            return 0.5;
        }
        sigmoid(f64::from(self.slope) * f64::from(m.score) + f64::from(self.intercept)) as f32
    }

    /// The effective score at which calibrated confidence is
    /// exactly `0.5`: `-intercept / slope`. Detections at or
    /// above this score are accepted by the default policy.
    pub fn decision_boundary(&self) -> f32 {
        -self.intercept / self.slope
    }

    /// Deterministic L2-penalized logistic fit (ADR-0091):
    /// Newton–Raphson on `(intercept, slope)` in `f64`, fixed
    /// iteration cap, convergence tolerance
    /// [`CALIBRATION_TOLERANCE`], penalty
    /// [`CALIBRATION_LAMBDA`] on the SLOPE ONLY (penalizing the
    /// intercept would drag the boundary toward score 0 — measured
    /// wrong on the synthetic sets). Points are class-weighted
    /// (inverse class frequency, weights summing to `n`): the
    /// eval set's class ratio is a construction artifact, not
    /// prevalence. Same points always give byte-identical params
    /// — no randomness, no wall clock, no I/O. Fail-closed on
    /// empty input, a single-class input, or a score outside
    /// `[-1, 1.2]`; a single-class input is NOT silently fitted —
    /// with no measured negative there is no boundary to place.
    pub fn fit(points: &[(f32, bool)]) -> Result<Self, CalibrationError> {
        if points.is_empty() {
            return Err(CalibrationError::Empty);
        }
        let mut any_positive = false;
        let mut any_negative = false;
        for &(score, label) in points {
            if !score.is_finite() {
                return Err(CalibrationError::NonFiniteScore(score));
            }
            if !(-1.0..=MAX_EFFECTIVE_SCORE).contains(&score) {
                return Err(CalibrationError::ScoreOutOfRange(score));
            }
            if label {
                any_positive = true;
            } else {
                any_negative = true;
            }
        }
        if !any_positive || !any_negative {
            return Err(CalibrationError::SingleClass(if any_positive {
                "positives"
            } else {
                "negatives"
            }));
        }
        // Class weights (ADR-0091): inverse-class-frequency,
        // `n / (2 * n_class)`, so each class totals `n / 2` and
        // the weights sum to `n` — the penalty keeps its scale.
        // The eval set's 32:1 ratio is a construction artifact
        // (every badge fixture yields exactly one positive;
        // negatives only arise from cross-matches), NOT the
        // real-world prevalence; unweighted, one measured
        // negative cannot bend a fit dominated by 32 positives
        // (boundary 0.64, the negative calibrated 0.92).
        let n = points.len() as f64;
        let n_positive = points.iter().filter(|(_, label)| *label).count() as f64;
        let n_negative = n - n_positive;
        let lambda = CALIBRATION_LAMBDA;
        let mut a = 0.0_f64; // intercept
        let mut b = 0.0_f64; // slope
        for _ in 0..CALIBRATION_MAX_ITERATIONS {
            let mut g0 = 0.0_f64;
            let mut g1 = lambda * b;
            let mut h00 = 0.0_f64;
            let mut h01 = 0.0_f64;
            let mut h11 = lambda;
            for &(score, label) in points {
                let x = f64::from(score);
                let y = if label { 1.0 } else { 0.0 };
                let class_weight = if label {
                    n / (2.0 * n_positive)
                } else {
                    n / (2.0 * n_negative)
                };
                let p = sigmoid(a + b * x);
                let r = p - y;
                let w = class_weight * p * (1.0 - p);
                g0 += class_weight * r;
                g1 += class_weight * r * x;
                h00 += w;
                h01 += w * x;
                h11 += w * x * x;
            }
            // H is positive-definite while any weight is nonzero
            // (lambda > 0 on the slope diagonal plus Cauchy–
            // Schwarz on the unpenalized part); a singular H means
            // every weight saturated, which cannot happen with
            // both classes present before convergence.
            let det = h00 * h11 - h01 * h01;
            if det <= 0.0 || !det.is_finite() {
                return Err(CalibrationError::SingularHessian);
            }
            let da = (h11 * g0 - h01 * g1) / det;
            let db = (h00 * g1 - h01 * g0) / det;
            a -= da;
            b -= db;
            if da.abs() < CALIBRATION_TOLERANCE && db.abs() < CALIBRATION_TOLERANCE {
                break;
            }
        }
        Self::new(b as f32, a as f32)
    }
}

/// Threshold policy for calibrated detections (ADR-0091): accept
/// when calibrated confidence `>= accept`. The default `0.5` is
/// the logistic decision boundary. The per-template raw
/// thresholds (badge 0.8 / text 0.75, manifest) are unchanged —
/// calibration attaches a confidence to kept matches, it does
/// not move the keep gate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CalibrationPolicy {
    /// Accept threshold, strictly inside `(0, 1)`.
    pub accept: f32,
}

impl Default for CalibrationPolicy {
    fn default() -> Self {
        Self {
            accept: DEFAULT_ACCEPT_THRESHOLD,
        }
    }
}

impl CalibrationPolicy {
    /// Build a policy, validated fail-closed.
    pub fn new(accept: f32) -> Result<Self, CalibrationError> {
        if !accept.is_finite() || accept <= 0.0 || accept >= 1.0 {
            return Err(CalibrationError::AcceptThreshold(accept));
        }
        Ok(Self { accept })
    }

    /// Whether a calibrated confidence is accepted.
    pub fn accepts(&self, confidence: f32) -> bool {
        confidence >= self.accept
    }
}

/// One measured eval point: a single returned match, labelled
/// against the fixture's ground truth (ADR-0091).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationPoint {
    /// Eval fixture file name, e.g. `badge-ai-generated-flat-light-corner.png`.
    pub fixture: String,
    /// Template that produced the match.
    pub template: String,
    /// RAW NCC score of the match — the fit input. The prior
    /// boost is NOT folded in (the prior is not evidence, and
    /// it would smear the positives: corner fixtures score
    /// +0.05 over centre ones for the same pixels).
    pub score: f32,
    /// Position-prior boost applied to this match, recorded for
    /// audit (the keep gate used `score + prior_boost`).
    pub prior_boost: f32,
    /// `true` iff the fixture is a badge fixture and this is its
    /// own template at IoU `>= 0.5` with the manifest box;
    /// every other returned match is `false`.
    pub label: bool,
    /// IoU with the manifest ground-truth box for positives;
    /// `None` for negatives and clean fixtures.
    pub iou: Option<f64>,
}

/// The measured dataset behind a committed calibration: every
/// returned match from the eval run, with stored class counts
/// that must agree with the points.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationDataset {
    /// Every returned match from the eval run, manifest order.
    pub points: Vec<CalibrationPoint>,
    /// Points with `label == true`; must agree with `points`.
    pub positive_count: usize,
    /// Points with `label == false`; must agree with `points`.
    pub negative_count: usize,
}

impl CalibrationDataset {
    /// Build a dataset from labelled points, counting the classes.
    pub fn new(points: Vec<CalibrationPoint>) -> Self {
        let positive_count = points.iter().filter(|p| p.label).count();
        let negative_count = points.len() - positive_count;
        Self {
            points,
            positive_count,
            negative_count,
        }
    }

    /// The `(score, label)` pairs the fit consumes.
    pub fn scores(&self) -> Vec<(f32, bool)> {
        self.points.iter().map(|p| (p.score, p.label)).collect()
    }
}

/// The committed calibration file
/// (`crates/engine/tests/fixtures/detect-eval/calibration.json`,
/// ADR-0091). It carries the fitted params, the policy, the full
/// measured dataset and provenance, so a re-fit from the dataset
/// reproduces the params and a detection is always traceable to
/// the pack and the fit that calibrated it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationData {
    /// Generator that produced this file (`pf-calibrate`).
    pub generator: String,
    /// Generator version (1).
    pub generator_version: u32,
    /// Eval-set source, always `"synthesized"` (fail-closed, the
    /// P2-023/P2-026 precedent).
    pub source: String,
    /// Template pack name (`prod`).
    pub pack: String,
    /// Template pack version (1).
    pub pack_version: u32,
    /// Detector stamp (`template-pack-prod-1`).
    pub detector_id: String,
    /// Calibrated kind (`badge` — text belongs to P2-035).
    pub kind: String,
    /// Matcher that produced the dataset
    /// (`match_pack_with_priors`).
    pub matcher: String,
    /// `top_k` per template used by the eval run.
    pub top_k: usize,
    /// Position priors used by the eval run (`default`).
    pub priors: String,
    /// The fitted logistic params.
    pub calibration: Calibration,
    /// The threshold policy.
    pub policy: CalibrationPolicy,
    /// The measured dataset the fit ran on.
    pub dataset: CalibrationDataset,
}

impl CalibrationData {
    /// Validate the file's internal consistency: params, policy,
    /// `source == "synthesized"`, and stored class counts that
    /// agree with the points.
    pub fn validate(&self) -> Result<(), CalibrationError> {
        Calibration::new(self.calibration.slope, self.calibration.intercept)?;
        CalibrationPolicy::new(self.policy.accept)?;
        if self.source != "synthesized" {
            return Err(CalibrationError::Source(self.source.clone()));
        }
        let positive = self.dataset.points.iter().filter(|p| p.label).count();
        let negative = self.dataset.points.len() - positive;
        if positive != self.dataset.positive_count || negative != self.dataset.negative_count {
            return Err(CalibrationError::CountMismatch(
                self.dataset.positive_count,
                self.dataset.negative_count,
            ));
        }
        Ok(())
    }

    /// Re-fit from the committed dataset: must reproduce the
    /// committed params within
    /// [`CALIBRATION_CHECK_TOLERANCE`] (`just calibrate-check`).
    pub fn refit(&self) -> Result<Calibration, CalibrationError> {
        Calibration::fit(&self.dataset.scores())
    }
}

/// Numerically stable sigmoid: `1 / (1 + exp(-z))`.
fn sigmoid(z: f64) -> f64 {
    if z >= 0.0 {
        1.0 / (1.0 + (-z).exp())
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spaces::Box2;
    use crate::template_pack::TemplateKind;

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    #[test]
    fn sigmoid_edges() {
        assert!(close(sigmoid(0.0) as f32, 0.5, 1e-6));
        assert!(sigmoid(100.0) > 0.999_999);
        assert!(sigmoid(-100.0) < 0.000_001);
        assert!(close(sigmoid(2.0) as f32, 0.880_797_1, 1e-6));
    }

    #[test]
    fn new_rejects_bad_params() {
        assert_eq!(
            Calibration::new(0.0, 0.0),
            Err(CalibrationError::Slope(0.0))
        );
        assert_eq!(
            Calibration::new(-1.0, 0.0),
            Err(CalibrationError::Slope(-1.0))
        );
        assert!(matches!(
            Calibration::new(f32::NAN, 0.0),
            Err(CalibrationError::Slope(_))
        ));
        assert_eq!(
            Calibration::new(1.0, f32::INFINITY),
            Err(CalibrationError::Intercept(f32::INFINITY))
        );
        assert!(Calibration::new(2.5, -3.0).is_ok());
    }

    #[test]
    fn calibrate_maps_scores_monotonically() {
        let c = Calibration::new(10.0, -9.0).unwrap();
        assert!(close(c.calibrate(0.9).unwrap(), 0.5, 1e-6));
        assert!(c.calibrate(1.0).unwrap() > 0.7);
        assert!(c.calibrate(0.8).unwrap() < 0.3);
        assert!(c.calibrate(0.0).unwrap() < 0.001);
        assert!(matches!(
            c.calibrate(f32::NAN),
            Err(CalibrationError::NonFiniteScore(_))
        ));
    }

    #[test]
    fn decision_boundary_is_the_half_point() {
        let c = Calibration::new(10.0, -9.0).unwrap();
        assert!(close(c.decision_boundary(), 0.9, 1e-6));
        assert!(close(
            c.calibrate(c.decision_boundary()).unwrap(),
            0.5,
            1e-5
        ));
    }

    #[test]
    fn fit_separable_data_stays_finite() {
        // Near-separated (the eval set's shape): positives at
        // ~0.99, negatives at ~0.85. An unpenalized MLE diverges
        // here; the penalized fit must stay finite and monotone.
        let mut points = Vec::new();
        for i in 0..32 {
            points.push((0.97 + 0.001 * (i as f32 % 4.0), true));
        }
        points.push((0.886, false));
        points.push((0.85, false));
        points.push((0.82, false));
        let c = Calibration::fit(&points).unwrap();
        assert!(c.slope.is_finite() && c.slope > 0.0);
        assert!(c.intercept.is_finite());
        assert!(c.calibrate(0.99).unwrap() > c.calibrate(0.886).unwrap());
        assert!(c.calibrate(0.886).unwrap() > c.calibrate(0.82).unwrap());
        assert!(c.calibrate(0.99).unwrap() > 0.5);
    }

    #[test]
    fn fit_overlapping_data_is_sane() {
        // Overlapping classes: positives centred 0.85, negatives
        // centred 0.65. The boundary must land between them.
        let mut points = Vec::new();
        for i in 0..20 {
            points.push((0.80 + 0.01 * (i as f32 % 10.0), true));
            points.push((0.60 + 0.01 * (i as f32 % 10.0), false));
        }
        let c = Calibration::fit(&points).unwrap();
        assert!(c.slope > 0.0);
        let b = c.decision_boundary();
        assert!(b > 0.65 && b < 0.85, "boundary {b} must split the classes");
        assert!(c.calibrate(0.9).unwrap() > 0.8);
        assert!(c.calibrate(0.5).unwrap() < 0.2);
    }

    #[test]
    fn fit_is_deterministic() {
        let points = vec![(0.99, true), (0.98, true), (0.88, false), (0.85, false)];
        let a = Calibration::fit(&points).unwrap();
        let b = Calibration::fit(&points).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn fit_rejects_degenerate_input() {
        assert_eq!(Calibration::fit(&[]), Err(CalibrationError::Empty));
        assert!(matches!(
            Calibration::fit(&[(f32::NAN, true)]),
            Err(CalibrationError::NonFiniteScore(_))
        ));
        assert_eq!(
            Calibration::fit(&[(1.5, true)]),
            Err(CalibrationError::ScoreOutOfRange(1.5))
        );
        assert_eq!(
            Calibration::fit(&[(-1.5, false)]),
            Err(CalibrationError::ScoreOutOfRange(-1.5))
        );
        // Effective scores may reach 1.2 (raw 1.0 + boost 0.20).
        assert!(Calibration::fit(&[(1.04, true), (0.85, false)]).is_ok());
        // A single-class input has no boundary to place — it is
        // an error, not a silent fit.
        assert_eq!(
            Calibration::fit(&[(0.99, true), (0.98, true)]),
            Err(CalibrationError::SingleClass("positives"))
        );
        assert_eq!(
            Calibration::fit(&[(0.85, false), (0.82, false)]),
            Err(CalibrationError::SingleClass("negatives"))
        );
    }

    #[test]
    fn policy_accepts_at_the_boundary() {
        let p = CalibrationPolicy::default();
        assert_eq!(p.accept, 0.5);
        assert!(p.accepts(0.5));
        assert!(p.accepts(0.9));
        assert!(!p.accepts(0.49));
        assert_eq!(
            CalibrationPolicy::new(0.0),
            Err(CalibrationError::AcceptThreshold(0.0))
        );
        assert_eq!(
            CalibrationPolicy::new(1.0),
            Err(CalibrationError::AcceptThreshold(1.0))
        );
        assert!(CalibrationPolicy::new(0.75).is_ok());
    }

    #[test]
    fn calibrate_match_uses_the_raw_score() {
        let c = Calibration::new(10.0, -9.0).unwrap();
        let m = Match {
            template: "badge-ai-generated".to_string(),
            kind: TemplateKind::Badge,
            score: 0.85,
            scale: 1.0,
            bbox: Box2::new(0, 0, 10, 10).unwrap(),
            prior_boost: 0.05,
        };
        // The boost must NOT count: the raw score 0.85 gives
        // ~0.38, and the boosted (effective 0.90) value 0.5
        // would be the wrong answer — the prior is not evidence.
        assert!(close(c.calibrate_match(&m), 0.377_541, 1e-5));
        let unboosted = Match {
            prior_boost: 0.0,
            ..m.clone()
        };
        assert_eq!(c.calibrate_match(&m), c.calibrate_match(&unboosted));
        assert!(close(
            c.calibrate_match(&m),
            c.calibrate(0.85).unwrap(),
            1e-6
        ));
    }

    #[test]
    fn calibration_data_json_round_trips_and_validates() {
        let data = CalibrationData {
            generator: "pf-calibrate".to_string(),
            generator_version: 1,
            source: "synthesized".to_string(),
            pack: "prod".to_string(),
            pack_version: 1,
            detector_id: "template-pack-prod-1".to_string(),
            kind: "all".to_string(),
            matcher: "match_pack_with_priors".to_string(),
            top_k: 4,
            priors: "default".to_string(),
            calibration: Calibration::new(12.0, -11.0).unwrap(),
            policy: CalibrationPolicy::default(),
            dataset: CalibrationDataset::new(vec![
                CalibrationPoint {
                    fixture: "a.png".to_string(),
                    template: "badge-ai".to_string(),
                    score: 0.99,
                    prior_boost: 0.05,
                    label: true,
                    iou: Some(1.0),
                },
                CalibrationPoint {
                    fixture: "clean.png".to_string(),
                    template: "badge-ai".to_string(),
                    score: 0.85,
                    prior_boost: 0.0,
                    label: false,
                    iou: None,
                },
            ]),
        };
        assert!(data.validate().is_ok());
        let json = serde_json::to_string(&data).unwrap();
        let back: CalibrationData = serde_json::from_str(&json).unwrap();
        assert_eq!(data, back);
        // A refit of this toy dataset need not equal the stored
        // params (they were invented); validation only checks
        // consistency, the check tool checks equality.
        let mut wrong_counts = data.clone();
        wrong_counts.dataset.positive_count = 99;
        assert_eq!(
            wrong_counts.validate(),
            Err(CalibrationError::CountMismatch(99, 1))
        );
        let mut wrong_source = data.clone();
        wrong_source.source = "scraped".to_string();
        assert!(wrong_source.validate().is_err());
    }
}
