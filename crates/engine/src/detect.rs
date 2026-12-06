//! detag-engine::detect — NCC multi-scale template matcher (P2-024, FR-D-01).
//!
//! Matches a loaded [`TemplatePack`] against a decoded (post-orientation)
//! RGBA image and returns the top-k matches per template above that
//! template's `match_threshold`, as decoded-space boxes ([`Box2<Decoded>`]).
//!
//! Design (ADR-0088, amended by the P2-024-PERF fix):
//! * Zero-mean normalized cross-correlation (the textbook NCC), NOT
//!   `imageproc::match_template`'s `CrossCorrelationNormalized` —
//!   that variant divides by the norms but never subtracts the mean,
//!   so a brightness-shifted badge scores low; and its kernel is a
//!   naive O(W·H·w·h) slide with no integral-image path, too slow at
//!   full 4K. The matcher still uses `imageproc`/`image` primitives
//!   (grayscale, resize) — the kernel itself is hand-rolled.
//! * TWO-STAGE kernel (the P2-024-PERF fix — the naive per-position
//!   fused pass measured 5.43 s at 4K against the < 2 s AC). The
//!   coarse sweep and the refine search score a deterministic
//!   SUBSAMPLE of each template (a uniform grid of at most
//!   [`SAMPLE_TARGET`] visible pixels), which is an exact zero-mean
//!   NCC on that subsample; candidates above the gate are then
//!   re-scored with the EXACT full-pixel NCC before anything is
//!   returned, so the final scores, boxes and thresholds are the
//!   same semantics as the naive kernel — only the candidate search
//!   is approximate, and it can only add candidates (the gate is
//!   re-checked exactly), never invent a match. Why subsampling
//!   instead of the ADR-0088-sketch integral images: the cross term
//!   Σ w·I·T is a correlation of the template against the image,
//!   which no summed-area table accelerates without an FFT; the
//!   window sums are the cheap part. Subsampling attacks the real
//!   cost (positions × template pixels) directly, deterministically.
//! * Coarse-to-fine (the bench prologue already pins the 512-wide
//!   match scale): the image is downscaled to [`MATCH_WIDTH`] wide
//!   (never upscaled), every template scale is swept there, peaks
//!   above `threshold - 0.10` are refined by a ±8 px local search at
//!   full resolution, and only refined scores `>= threshold` are
//!   returned. The coarse gate is deliberately looser than the
//!   threshold — downscale filtering moves scores a little, and a
//!   true match must never be dropped by the coarse pass.
//! * Scales and thresholds come from the pack manifest
//!   (`params.scales`, `params.match_threshold`) — the manifest IS
//!   the matcher config; there is no separate config file yet
//!   (P2-028 pins the pack version in config).
//! * No caller yet (position priors P2-025, golden tests P2-030,
//!   pipeline Phase 3) — library function + tests + bench, the
//!   P2-003–P2-021 parse-only precedent.
//!
//! Position priors (P2-025, ADR-0089): [`PositionPriors`] boosts
//! matches whose box centre falls in a likely zone — the four
//! corners or the bottom band — by an additive [`PositionPriors::boost`]
//! on the final score. The boost applies AFTER refine, at the
//! threshold check only: the coarse gate (`threshold - 0.10`) is
//! already looser than any boost, so a match the boost would rescue
//! already passes the coarse sweep, and the sweep cost (the 4K
//! < 2 s AC) is untouched. [`match_pack`] matches with priors
//! disabled (today's behaviour); [`match_pack_with_priors`] takes
//! explicit priors. The raw NCC score is always preserved on the
//! match ([`Match::score`]); the boost rides separately
//! ([`Match::prior_boost`]) so a boosted score is never mistaken
//! for a measured one.

use crate::spaces::{Box2, Decoded, Scale, Scaled};
use crate::template_pack::{Template, TemplateKind, TemplatePack};
use image::{imageops, GrayImage, RgbaImage};
use thiserror::Error;

/// Coarse match scale: images wider than this are downscaled to
/// [`MATCH_WIDTH`] wide before the NCC sweep (the bench prologue's
/// match scale). Narrower images match at native resolution.
pub const MATCH_WIDTH: u32 = 512;

/// Local-search radius (pixels, full resolution) around a coarse
/// peak during refinement.
const REFINE_RADIUS: i32 = 8;

/// Most coarse peaks kept per template-scale for refinement.
const MAX_COARSE_PEAKS: usize = 8;

/// Most sampled-score candidates exact-verified per coarse sweep
/// (the exact NCC re-checks the gate, so only true peaks refine).
const VERIFY_CANDIDATES: usize = 64;

/// Most sampled-score positions exact-verified per refine search.
const REFINE_EXACT_TOP: usize = 5;

/// Target ceiling for the deterministic subsample each template
/// scale is swept/searched with (a uniform pixel grid; smaller
/// templates keep every pixel). The subsample is an exact NCC on
/// its own pixels, so ~128 samples estimate the full score closely
/// while the per-position cost stops scaling with template size.
const SAMPLE_TARGET: usize = 128;

/// How far below the template threshold the coarse gate sits
/// (downscale filtering moves scores a little).
const COARSE_GATE_MARGIN: f32 = 0.10;

/// Default corner-zone size: each corner zone spans this fraction
/// of the image width and height (ADR-0089).
const DEFAULT_CORNER_FRACTION: f32 = 0.25;

/// Default bottom-band height: the bottom band spans this fraction
/// of the image height, full width (ADR-0089).
const DEFAULT_BOTTOM_BAND_FRACTION: f32 = 0.15;

/// Default prior boost: additive score bonus for a match whose box
/// centre falls in a prior zone (ADR-0089).
const DEFAULT_BOOST: f32 = 0.05;

/// Largest corner/bottom-band fraction a prior may claim: above
/// half the image a "corner" zone would overlap its opposite
/// corner, so the zone stops being a corner (ADR-0089).
const MAX_ZONE_FRACTION: f32 = 0.5;

/// Largest prior boost: a boost above this could rescue a 0.60
/// match past a 0.80 threshold, which stops being a *weak* prior
/// (ADR-0089).
const MAX_BOOST: f32 = 0.20;

/// IoU above which two matches of one template are the same
/// detection (the lower score is dropped).
const DEDUP_IOU: f64 = 0.5;

/// A template scale smaller than this in either dimension is
/// degenerate (NCC on a sliver is noise) and is skipped.
const MIN_TEMPLATE_PX: u32 = 4;

/// One template match: the template that matched, where, at what
/// scale, and how strongly (full-resolution zero-mean NCC score,
/// `[-1, 1]`, `>=` the template's `match_threshold`). When position
/// priors apply, the match is kept when `score + prior_boost >=
/// threshold`; `score` itself is always the raw measured NCC.
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    /// Template name, e.g. `badge-ai-generated`.
    pub template: String,
    /// Badge or text mark.
    pub kind: TemplateKind,
    /// Full-resolution NCC score.
    pub score: f32,
    /// Template scale that matched (from `params.scales`).
    pub scale: f32,
    /// Match box in DECODED space (post-orientation pixels).
    pub bbox: Box2<Decoded>,
    /// Position-prior boost applied to this match (`0.0` when
    /// priors are disabled or the box centre falls outside every
    /// prior zone). The kept/returned decision uses `score +
    /// prior_boost`; the reported `score` is never inflated.
    pub prior_boost: f32,
}

/// Failures of [`match_pack`].
#[derive(Debug, Error, PartialEq)]
pub enum MatchError {
    /// The input image has a zero dimension.
    #[error("cannot match an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// `top_k` must be `>= 1`.
    #[error("top_k must be >= 1, got 0")]
    TopKZero,
    /// A threshold override must be finite with `0.0 < t <= 1.0`
    /// (the pack loader's rule, P2-040).
    #[error("threshold override must be finite with 0.0 < t <= 1.0, got {0}")]
    Threshold(f32),
}

/// Failures of [`PositionPriors::new`].
#[derive(Debug, Error, PartialEq)]
pub enum PriorError {
    /// `corner_fraction` must be in `(0, 0.5]`.
    #[error("corner_fraction must be in (0, 0.5], got {0}")]
    CornerFraction(f32),
    /// `bottom_band_fraction` must be in `(0, 0.5]`.
    #[error("bottom_band_fraction must be in (0, 0.5], got {0}")]
    BottomBandFraction(f32),
    /// `boost` must be in `[0, 0.20]`.
    #[error("boost must be in [0, 0.20], got {0}")]
    Boost(f32),
}

/// Position priors for the matcher (P2-025, ADR-0089): visible AI
/// badges and caption strips are conventionally placed in a corner
/// (usually bottom-right) or along the bottom band, so a match
/// whose box centre falls there gets a small additive boost. The
/// prior is deliberately weak — it can only rescue a
/// near-threshold match, never invent one from noise (a random
/// patch scores ~0, far below any threshold even boosted).
///
/// The zones are fractions of the image, so the same priors apply
/// at every tier. A match in two zones at once (a bottom corner is
/// both a corner and the bottom band) gets the boost ONCE, never
/// doubled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionPriors {
    /// Each corner zone spans this fraction of the image width and
    /// height. Range `(0, 0.5]`.
    pub corner_fraction: f32,
    /// The bottom band spans this fraction of the image height,
    /// full width. Range `(0, 0.5]`.
    pub bottom_band_fraction: f32,
    /// Additive score bonus for a match in a prior zone. Range
    /// `[0, 0.20]`; `0.0` disables the prior.
    pub boost: f32,
}

impl Default for PositionPriors {
    /// The documented defaults (ADR-0089): corners 25% x 25%,
    /// bottom band 15% of height, boost +0.05.
    fn default() -> Self {
        Self {
            corner_fraction: DEFAULT_CORNER_FRACTION,
            bottom_band_fraction: DEFAULT_BOTTOM_BAND_FRACTION,
            boost: DEFAULT_BOOST,
        }
    }
}

impl PositionPriors {
    /// Build priors with explicit values, validated fail-closed
    /// (ADR-0089): `corner_fraction` and `bottom_band_fraction`
    /// in `(0, 0.5]`, `boost` in `[0, 0.20]`.
    pub fn new(
        corner_fraction: f32,
        bottom_band_fraction: f32,
        boost: f32,
    ) -> Result<Self, PriorError> {
        if !(corner_fraction > 0.0 && corner_fraction <= MAX_ZONE_FRACTION) {
            return Err(PriorError::CornerFraction(corner_fraction));
        }
        if !(bottom_band_fraction > 0.0 && bottom_band_fraction <= MAX_ZONE_FRACTION) {
            return Err(PriorError::BottomBandFraction(bottom_band_fraction));
        }
        if !(0.0..=MAX_BOOST).contains(&boost) {
            return Err(PriorError::Boost(boost));
        }
        Ok(Self {
            corner_fraction,
            bottom_band_fraction,
            boost,
        })
    }

    /// Priors that change nothing: boost `0.0`, so no match is
    /// ever rescued or re-ranked regardless of zone.
    pub fn disabled() -> Self {
        Self {
            corner_fraction: DEFAULT_CORNER_FRACTION,
            bottom_band_fraction: DEFAULT_BOTTOM_BAND_FRACTION,
            boost: 0.0,
        }
    }

    /// Whether the box CENTRE falls in a prior zone (a corner zone
    /// or the bottom band), centre-keyed (not overlap-keyed): a
    /// large central detection that merely touches a corner gets
    /// nothing; a mark taller than ~2x the band whose centre sits
    /// above the band gets no band boost. Shared by [`Self::boost_for`]
    /// and the overlay classifier (P2-037, ADR-0100) so the zones
    /// have exactly one definition. All arithmetic is `f64` so a
    /// `u32::MAX` corner cannot overflow (the mask-ops-guide
    /// precedent).
    pub fn in_prior_zone(
        &self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        image_width: u32,
        image_height: u32,
    ) -> bool {
        if image_width == 0 || image_height == 0 {
            return false;
        }
        let cx = x as f64 + width as f64 / 2.0;
        let cy = y as f64 + height as f64 / 2.0;
        let w = image_width as f64;
        let h = image_height as f64;
        let cw = w * f64::from(self.corner_fraction);
        let ch = h * f64::from(self.corner_fraction);
        let in_corner = (cx < cw || cx >= w - cw) && (cy < ch || cy >= h - ch);
        let in_band = cy >= h - h * f64::from(self.bottom_band_fraction);
        in_corner || in_band
    }

    /// The boost for a match box in an image of `width` x
    /// `height`: `boost` when the box CENTRE falls in a corner
    /// zone or the bottom band, else `0.0`. Centre-keyed (not
    /// overlap-keyed): a large central detection that merely
    /// touches a corner gets nothing; a mark taller than ~2x the
    /// band whose centre sits above the band gets no band boost
    /// (it may still get the corner boost). All arithmetic is
    /// `f64` so a `u32::MAX` corner cannot overflow (the
    /// mask-ops-guide precedent).
    pub fn boost_for(&self, bbox: &Box2<Decoded>, width: u32, height: u32) -> f32 {
        if self.boost == 0.0 || width == 0 || height == 0 {
            return 0.0;
        }
        if self.in_prior_zone(bbox.x, bbox.y, bbox.width, bbox.height, width, height) {
            self.boost
        } else {
            0.0
        }
    }
}

/// Match every template in `pack` against `image` (decoded-space
/// RGBA) and return the top-`top_k` matches per template, best
/// score first. Deterministic (FR-D-06): same image + pack gives
/// byte-identical output — iteration order is manifest order and
/// all sorts are stable. Position priors are DISABLED: this is
/// today's behaviour, unchanged. For priors see
/// [`match_pack_with_priors`].
pub fn match_pack(
    image: &RgbaImage,
    pack: &TemplatePack,
    top_k: usize,
) -> Result<Vec<Match>, MatchError> {
    match_pack_with_priors(image, pack, top_k, &PositionPriors::disabled())
}

/// Match with explicit position priors (P2-025, ADR-0089): after
/// refine, each match gets `priors.boost_for(bbox, w, h)` and is
/// kept when `score + prior_boost >= threshold`; ranking is by
/// the effective score (`score + prior_boost`), best first. The
/// boost never changes the sweep or the refine — only the final
/// keep/rank decision — so the 4K < 2 s bench AC is unaffected.
/// `Match.score` always carries the raw measured NCC.
pub fn match_pack_with_priors(
    image: &RgbaImage,
    pack: &TemplatePack,
    top_k: usize,
    priors: &PositionPriors,
) -> Result<Vec<Match>, MatchError> {
    match_pack_inner(image, pack, top_k, priors, None)
}

/// Match with explicit position priors and a single threshold
/// override (P2-040, ADR-0103): every template's
/// `match_threshold` is replaced by `threshold` for this call —
/// the coarse gate, the keep check, and the ranking all use the
/// override. The pack is untouched: its manifest thresholds stay
/// as configured, so the override is a what-if probe, never a
/// config change. The override must satisfy the pack loader's
/// rule (finite, `0.0 < t <= 1.0`), else [`MatchError::Threshold`].
///
/// This is the threshold-tuning harness's floor run: one call at
/// a low floor (e.g. 0.50) returns every match a higher threshold
/// would return — and, where the coarse gate would have dropped a
/// peak that refines above the threshold, MORE. A direct run at
/// threshold `t` can therefore UNDERCOUNT matches (the coarse
/// gate is `t - 0.10`, and coarse-to-refine drift can exceed
/// that margin: on the P2-026 eval set the floor run finds one
/// extra FP at 0.80 — a `text-ai` match refining to 0.8026 that
/// the direct run's gate drops). So the floor run's kept set,
/// restricted to effective score `>= t`, is a SUPERSET of a
/// direct run at `t`, not an equal: the sweep measures the
/// exact-match threshold response (what the matcher would return
/// with a perfect coarse gate), while the production matcher at
/// `t` may return fewer matches. The superset direction is what
/// makes the sweep sound: no match a direct run would return is
/// ever missing from the floor run — the coarse gate, the peak
/// cap, the exact-verify cap, dedup, and top_k are all monotone
/// in the threshold (every match kept at `t` outranks every
/// match in `[floor, t)`), so the floor run's peak set contains
/// every direct run's peak set.
pub fn match_pack_with_threshold(
    image: &RgbaImage,
    pack: &TemplatePack,
    top_k: usize,
    priors: &PositionPriors,
    threshold: f32,
) -> Result<Vec<Match>, MatchError> {
    if !threshold.is_finite() || threshold <= 0.0 || threshold > 1.0 {
        return Err(MatchError::Threshold(threshold));
    }
    match_pack_inner(image, pack, top_k, priors, Some(threshold))
}

fn match_pack_inner(
    image: &RgbaImage,
    pack: &TemplatePack,
    top_k: usize,
    priors: &PositionPriors,
    threshold_override: Option<f32>,
) -> Result<Vec<Match>, MatchError> {
    if image.width() == 0 || image.height() == 0 {
        return Err(MatchError::EmptyImage(image.width(), image.height()));
    }
    if top_k == 0 {
        return Err(MatchError::TopKZero);
    }
    let (coarse, scale) = coarse_image(image);
    let coarse_gray = imageops::grayscale(&coarse);
    let full_gray = imageops::grayscale(image);

    let mut matches = Vec::new();
    for template in &pack.templates {
        let threshold = threshold_override.unwrap_or(template.params.match_threshold);
        let mut found = Vec::new();
        for &s in &template.params.scales {
            // Coarse sweep at this template scale.
            let Some(prep) = PreparedTemplate::new(template, s, &scale) else {
                continue;
            };
            let peaks = coarse_peaks(&coarse_gray, &prep, threshold - COARSE_GATE_MARGIN);
            // Refine each coarse peak at full resolution.
            for (cx, cy, _) in peaks {
                let Some(mut m) = refine(&full_gray, image, template, s, &scale, cx, cy) else {
                    continue;
                };
                // Position prior: boost the keep decision (and the
                // rank), never the measured score. The coarse gate
                // is threshold - 0.10, looser than any boost, so a
                // match the boost would rescue already survived
                // the sweep — the prior cannot resurrect a peak
                // the sweep dropped.
                m.prior_boost = priors.boost_for(&m.bbox, image.width(), image.height());
                if m.score + m.prior_boost >= threshold {
                    found.push(m);
                }
            }
        }
        // Best effective score first, drop overlapping detections
        // of this template, keep top_k.
        found.sort_by(|a, b| (b.score + b.prior_boost).total_cmp(&(a.score + a.prior_boost)));
        let mut kept: Vec<Match> = Vec::new();
        for m in found {
            if kept
                .iter()
                .any(|k: &Match| box_iou(&k.bbox, &m.bbox) > DEDUP_IOU)
            {
                continue;
            }
            kept.push(m);
            if kept.len() == top_k {
                break;
            }
        }
        matches.extend(kept);
    }
    matches.sort_by(|a, b| (b.score + b.prior_boost).total_cmp(&(a.score + a.prior_boost)));
    Ok(matches)
}

/// Downscale `image` to the coarse match scale. Returns the coarse
/// image plus the scale that maps decoded space to it (`Scale::new`
/// is `coarse/full`, so [`Box2<Scaled>::to_decoded`] maps back).
/// Images at or below [`MATCH_WIDTH`] match at native resolution.
fn coarse_image(image: &RgbaImage) -> (RgbaImage, Scale) {
    let (w, h) = (image.width(), image.height());
    if w <= MATCH_WIDTH {
        return (image.clone(), Scale::identity());
    }
    let cw = MATCH_WIDTH;
    let ch = ((u64::from(h) * u64::from(cw) / u64::from(w)) as u32).max(1);
    let small = imageops::resize(image, cw, ch, imageops::FilterType::Triangle);
    let scale = Scale::new(cw, w).expect("match scale is a valid rational");
    (small, scale)
}

/// A template prepared for one scale: resized to its match-scale
/// size with only its visible (alpha > 0) pixels kept, as a sparse
/// list — transparent pack background never enters the score.
struct PreparedTemplate {
    scale: f32,
    width: u32,
    height: u32,
    /// (dx, dy, gray value, alpha weight) for visible pixels only.
    pixels: Vec<(u32, u32, f32, f32)>,
    sum_w: f32,
    sum_wt: f32,
    sum_wt2: f32,
    /// Deterministic uniform-grid subsample of `pixels` (at most
    /// [`SAMPLE_TARGET`]), used for the sweep/search stages; the
    /// exact NCC re-checks every candidate on the full `pixels`.
    sample: Vec<(u32, u32, f32, f32)>,
    sum_w_s: f32,
    sum_wt_s: f32,
    sum_wt2_s: f32,
}

impl PreparedTemplate {
    /// Prepare `template` at `template_scale` for the match scale
    /// `scale` (decoded → coarse). Returns `None` when the scale
    /// cannot match: the resized template is degenerate (<
    /// [`MIN_TEMPLATE_PX`] px) or larger than the coarse image.
    fn new(template: &Template, template_scale: f32, scale: &Scale) -> Option<Self> {
        // Match-scale size: native * template scale * (coarse/full).
        let factor = (scale.num as f32) / (scale.den as f32);
        let w = ((template.width as f32) * template_scale * factor).round() as u32;
        let h = ((template.height as f32) * template_scale * factor).round() as u32;
        if w < MIN_TEMPLATE_PX || h < MIN_TEMPLATE_PX {
            return None;
        }
        let resized = imageops::resize(&template.image, w, h, imageops::FilterType::Triangle);
        Self::from_image(&resized, template_scale)
    }

    /// Build from an already-resized RGBA template image (its
    /// pixels at the size this scale needs). Returns `None` when
    /// no pixel is visible.
    fn from_image(resized: &RgbaImage, template_scale: f32) -> Option<Self> {
        let (w, h) = (resized.width(), resized.height());
        let gray = imageops::grayscale(resized);
        let mut pixels = Vec::new();
        let mut sum_w = 0.0f32;
        let mut sum_wt = 0.0f32;
        let mut sum_wt2 = 0.0f32;
        for (x, y, px) in resized.enumerate_pixels() {
            let a = px[3];
            if a == 0 {
                continue;
            }
            let weight = f32::from(a) / 255.0;
            let t = f32::from(gray.get_pixel(x, y)[0]);
            pixels.push((x, y, t, weight));
            sum_w += weight;
            sum_wt += weight * t;
            sum_wt2 += weight * t * t;
        }
        if pixels.is_empty() || sum_w <= 0.0 {
            return None;
        }
        // Uniform-grid subsample: stride k keeps at most
        // SAMPLE_TARGET pixels (small templates keep them all).
        // Grid-aligned, not raster-ordered, so the sample covers
        // the whole template even for large ones.
        let k = ((pixels.len() as f64 / SAMPLE_TARGET as f64).sqrt().ceil() as u32).max(1);
        let mut sample = Vec::new();
        let mut sum_w_s = 0.0f32;
        let mut sum_wt_s = 0.0f32;
        let mut sum_wt2_s = 0.0f32;
        for &(x, y, t, w) in &pixels {
            if x % k == 0 && y % k == 0 {
                sample.push((x, y, t, w));
                sum_w_s += w;
                sum_wt_s += w * t;
                sum_wt2_s += w * t * t;
            }
        }
        debug_assert!(!sample.is_empty() && sum_w_s > 0.0);
        Some(Self {
            scale: template_scale,
            width: w,
            height: h,
            pixels,
            sum_w,
            sum_wt,
            sum_wt2,
            sample,
            sum_w_s,
            sum_wt_s,
            sum_wt2_s,
        })
    }

    /// Zero-mean NCC of this template against `gray` at top-left
    /// `(x, y)`. One fused pass over the visible pixels. Returns
    /// `0.0` for a flat window or flat template (undefined NCC).
    /// Callers guarantee the template fits at `(x, y)`.
    fn ncc_at(&self, gray: &GrayImage, x: u32, y: u32) -> f32 {
        debug_assert!(x + self.width <= gray.width() && y + self.height <= gray.height());
        let raw = gray.as_raw();
        let stride = gray.width() as usize;
        let mut swi = 0.0f32;
        let mut swi2 = 0.0f32;
        let mut swit = 0.0f32;
        for &(dx, dy, t, w) in &self.pixels {
            let i =
                f32::from(raw[(y as usize + dy as usize) * stride + (x as usize + dx as usize)]);
            swi += w * i;
            swi2 += w * i * i;
            swit += w * i * t;
        }
        let mean_i = swi / self.sum_w;
        let mean_t = self.sum_wt / self.sum_w;
        let var_i = swi2 / self.sum_w - mean_i * mean_i;
        let var_t = self.sum_wt2 / self.sum_w - mean_t * mean_t;
        if var_i <= 0.0 || var_t <= 0.0 {
            return 0.0;
        }
        let cov = swit / self.sum_w - mean_i * mean_t;
        (cov / (var_i.sqrt() * var_t.sqrt())).clamp(-1.0, 1.0)
    }

    /// Sampled zero-mean NCC: the same formula as [`Self::ncc_at`]
    /// but over the deterministic subsample only. An exact NCC on
    /// the subsample's pixels — cheap enough to sweep every
    /// position, accurate enough to rank candidates (a true match
    /// scores ~1.0 on the subsample too). Callers re-check every
    /// candidate with the exact [`Self::ncc_at`].
    fn ncc_at_sampled(&self, gray: &GrayImage, x: u32, y: u32) -> f32 {
        debug_assert!(x + self.width <= gray.width() && y + self.height <= gray.height());
        let raw = gray.as_raw();
        let stride = gray.width() as usize;
        let mut swi = 0.0f32;
        let mut swi2 = 0.0f32;
        let mut swit = 0.0f32;
        for &(dx, dy, t, w) in &self.sample {
            let i =
                f32::from(raw[(y as usize + dy as usize) * stride + (x as usize + dx as usize)]);
            swi += w * i;
            swi2 += w * i * i;
            swit += w * i * t;
        }
        let mean_i = swi / self.sum_w_s;
        let mean_t = self.sum_wt_s / self.sum_w_s;
        let var_i = swi2 / self.sum_w_s - mean_i * mean_i;
        let var_t = self.sum_wt2_s / self.sum_w_s - mean_t * mean_t;
        if var_i <= 0.0 || var_t <= 0.0 {
            return 0.0;
        }
        let cov = swit / self.sum_w_s - mean_i * mean_t;
        (cov / (var_i.sqrt() * var_t.sqrt())).clamp(-1.0, 1.0)
    }
}

/// Sweep `prep` over `gray`; return the coarse peaks at/above
/// `gate` as `(x, y, score)` in coarse pixels, best first,
/// suppressed so no two peaks share a neighbourhood (centres more
/// than half a template apart), at most [`MAX_COARSE_PEAKS`].
/// Two stages: the sweep scores the deterministic subsample at
/// every position, the top [`VERIFY_CANDIDATES`] candidates are
/// re-scored with the exact NCC, and only exact scores `>= gate`
/// reach the peak list — so the gate semantics are identical to
/// the naive kernel, at ~1/10th the sweep cost.
fn coarse_peaks(gray: &GrayImage, prep: &PreparedTemplate, gate: f32) -> Vec<(u32, u32, f32)> {
    if prep.width > gray.width() || prep.height > gray.height() {
        return Vec::new();
    }
    let (max_x, max_y) = (gray.width() - prep.width, gray.height() - prep.height);
    let mut scored: Vec<(u32, u32, f32)> = Vec::new();
    for y in 0..=max_y {
        for x in 0..=max_x {
            let s = prep.ncc_at_sampled(gray, x, y);
            if s >= gate {
                scored.push((x, y, s));
            }
        }
    }
    scored.sort_by(|a, b| b.2.total_cmp(&a.2));
    scored.truncate(VERIFY_CANDIDATES);
    let mut verified: Vec<(u32, u32, f32)> = Vec::new();
    for (x, y, _) in scored {
        let s = prep.ncc_at(gray, x, y);
        if s >= gate {
            verified.push((x, y, s));
        }
    }
    verified.sort_by(|a, b| b.2.total_cmp(&a.2));
    let mut peaks = Vec::new();
    for (x, y, s) in verified {
        let clash = peaks.iter().any(|&(px, py, _): &(u32, u32, f32)| {
            (x.abs_diff(px) <= prep.width / 2) && (y.abs_diff(py) <= prep.height / 2)
        });
        if !clash {
            peaks.push((x, y, s));
            if peaks.len() == MAX_COARSE_PEAKS {
                break;
            }
        }
    }
    peaks
}

/// Refine one coarse peak at full resolution: map the coarse box
/// back to decoded space, then a ±[`REFINE_RADIUS`] px local search
/// with the full-resolution template. Returns `None` when the
/// full-resolution template cannot fit the image at this scale.
#[allow(clippy::too_many_arguments)]
fn refine(
    full_gray: &GrayImage,
    image: &RgbaImage,
    template: &Template,
    template_scale: f32,
    scale: &Scale,
    cx: u32,
    cy: u32,
) -> Option<Match> {
    // Full-resolution template size for this scale.
    let fw = ((template.width as f32) * template_scale).round() as u32;
    let fh = ((template.height as f32) * template_scale).round() as u32;
    if fw < MIN_TEMPLATE_PX || fh < MIN_TEMPLATE_PX || fw > image.width() || fh > image.height() {
        return None;
    }
    // Anchor: the coarse peak's box mapped back to decoded space.
    let coarse_box = Box2::<Scaled>::new(cx, cy, 1, 1).ok()?;
    let anchor = coarse_box.to_decoded(*scale);
    // The full-res prepared template (same pixels, full size).
    let resized = imageops::resize(&template.image, fw, fh, imageops::FilterType::Triangle);
    let full_prep = PreparedTemplate::from_image(&resized, template_scale)?;
    let (max_x, max_y) = (image.width() - fw, image.height() - fh);
    // Search ±REFINE_RADIUS with the sampled NCC, then exact-score
    // the top REFINE_EXACT_TOP positions: the final score is exact,
    // the search is ~50x cheaper than scoring all 289 positions
    // exactly (the 1080p-anomaly lever — spurious coarse peaks were
    // paying a full exact refine each).
    let mut searched: Vec<(u32, u32, f32)> = Vec::new();
    for oy in -REFINE_RADIUS..=REFINE_RADIUS {
        for ox in -REFINE_RADIUS..=REFINE_RADIUS {
            let nx = anchor.x as i64 + i64::from(ox);
            let ny = anchor.y as i64 + i64::from(oy);
            if nx < 0 || ny < 0 || nx > i64::from(max_x) || ny > i64::from(max_y) {
                continue;
            }
            let s = full_prep.ncc_at_sampled(full_gray, nx as u32, ny as u32);
            searched.push((nx as u32, ny as u32, s));
        }
    }
    searched.sort_by(|a, b| b.2.total_cmp(&a.2));
    searched.truncate(REFINE_EXACT_TOP);
    let mut best = (anchor.x.min(max_x), anchor.y.min(max_y), f32::NEG_INFINITY);
    for (nx, ny, _) in searched {
        let s = full_prep.ncc_at(full_gray, nx, ny);
        if s > best.2 {
            best = (nx, ny, s);
        }
    }
    let bbox = Box2::<Decoded>::new(best.0, best.1, fw, fh).ok()?;
    Some(Match {
        template: template.name.clone(),
        kind: template.kind,
        score: best.2,
        scale: full_prep.scale,
        bbox,
        // Filled in by match_pack_with_priors (it owns the priors);
        // refine itself is prior-agnostic.
        prior_boost: 0.0,
    })
}

/// Intersection-over-union of two decoded-space boxes.
fn box_iou(a: &Box2<Decoded>, b: &Box2<Decoded>) -> f64 {
    let x0 = a.x.max(b.x) as u64;
    let y0 = a.y.max(b.y) as u64;
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }
    let inter = (x1 - x0) * (y1 - y0);
    let union = a.area() + b.area() - inter;
    inter as f64 / union as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template_pack::TemplatePack;
    use image::{Rgba, RgbaImage};

    /// Repo `templates/prod`, loaded once per test (small: 8 PNGs).
    fn prod_pack() -> TemplatePack {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("templates")
            .join("prod");
        TemplatePack::load(&dir).expect("prod pack loads")
    }

    /// The pack reduced to one template (keeps unit tests fast: the
    /// sweep cost is per template-scale).
    fn single_pack(pack: &TemplatePack, name: &str) -> TemplatePack {
        let mut p = TemplatePack {
            pack: pack.pack.clone(),
            version: pack.version,
            label: pack.label.clone(),
            source: pack.source.clone(),
            templates: pack
                .templates
                .iter()
                .filter(|t| t.name == name)
                .cloned()
                .collect(),
        };
        p.templates.shrink_to_fit();
        p
    }

    /// Alpha-composite `fg` onto `bg` at `(x, y)` (straight alpha).
    fn paste(bg: &mut RgbaImage, fg: &RgbaImage, x: u32, y: u32) {
        for (dx, dy, px) in fg.enumerate_pixels() {
            let a = f32::from(px[3]) / 255.0;
            if a == 0.0 {
                continue;
            }
            let out = bg.get_pixel_mut(x + dx, y + dy);
            for c in 0..3 {
                out[c] = ((f32::from(px[c]) * a) + (f32::from(out[c]) * (1.0 - a))).round() as u8;
            }
            out[3] = 255;
        }
    }

    /// Flat mid-gray background (NCC denominator is zero on a flat
    /// image, so a lone template can only match where pasted).
    fn background(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([128, 128, 128, 255]))
    }

    #[test]
    fn exact_paste_is_found_at_scale_one() {
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let mut img = background(320, 200);
        paste(&mut img, &template.image, 100, 50);
        let found = match_pack(&img, &pack, 3).expect("match runs");
        assert_eq!(found.len(), 1, "one match, got {found:?}");
        let m = &found[0];
        assert_eq!(m.template, "badge-ai");
        assert!(m.score > 0.95, "score {} should be ~1.0", m.score);
        assert!((m.scale - 1.0).abs() < f32::EPSILON, "scale {}", m.scale);
        assert_eq!((m.bbox.x, m.bbox.y), (100, 50), "box {:?}", m.bbox);
        assert_eq!((m.bbox.width, m.bbox.height), (160, 120));
    }

    #[test]
    fn half_scale_paste_is_found_at_scale_half() {
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let small = imageops::resize(&template.image, 80, 60, imageops::FilterType::Triangle);
        let mut img = background(320, 200);
        paste(&mut img, &small, 60, 30);
        let found = match_pack(&img, &pack, 3).expect("match runs");
        assert_eq!(found.len(), 1, "one match, got {found:?}");
        let m = &found[0];
        assert_eq!(m.template, "badge-ai");
        assert!(m.score > 0.95, "score {} should be ~1.0", m.score);
        assert!((m.scale - 0.5).abs() < f32::EPSILON, "scale {}", m.scale);
        assert_eq!((m.bbox.x, m.bbox.y), (60, 30), "box {:?}", m.bbox);
        assert_eq!((m.bbox.width, m.bbox.height), (80, 60));
    }

    #[test]
    fn clean_image_has_no_matches() {
        let pack = prod_pack();
        let img = background(320, 200);
        let found = match_pack(&img, &pack, 3).expect("match runs");
        assert!(found.is_empty(), "clean image must not match: {found:?}");
    }

    #[test]
    fn same_badge_twice_gives_two_matches() {
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let mut img = background(512, 288);
        paste(&mut img, &template.image, 20, 20);
        paste(&mut img, &template.image, 300, 150);
        let found = match_pack(&img, &pack, 3).expect("match runs");
        assert_eq!(found.len(), 2, "two pastes, got {found:?}");
        assert!(found.iter().all(|m| m.score > 0.95));
    }

    #[test]
    fn wrong_template_does_not_match() {
        // Paste text-ai; the badge-ai template must not claim it.
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let text = full.get("text-ai").expect("text-ai in pack");
        let mut img = background(320, 200);
        paste(&mut img, &text.image, 100, 50);
        let found = match_pack(&img, &pack, 3).expect("match runs");
        assert!(found.is_empty(), "badge must not match text: {found:?}");
    }

    #[test]
    fn match_is_deterministic() {
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let mut img = background(320, 200);
        paste(&mut img, &template.image, 100, 50);
        let a = match_pack(&img, &pack, 3).expect("match runs");
        let b = match_pack(&img, &pack, 3).expect("match runs");
        assert_eq!(a, b, "same image + pack must give identical matches");
    }

    #[test]
    fn empty_image_and_zero_top_k_are_errors() {
        let pack = prod_pack();
        let empty = RgbaImage::new(0, 0);
        assert_eq!(
            match_pack(&empty, &pack, 3),
            Err(MatchError::EmptyImage(0, 0))
        );
        let img = background(64, 64);
        assert_eq!(match_pack(&img, &pack, 0), Err(MatchError::TopKZero));
    }

    /// Paste `fg` then occlude the right `frac` of the pasted box
    /// with flat gray — a deterministic partial match whose raw NCC
    /// lands just below the badge threshold (the ablation fixture).
    /// At `frac = 0.1` the raw score is ~0.78 (corner, scale 1.0)
    /// and ~0.76 (band, scale 0.5): inside the boost window, so
    /// the prior rescues it and only it.
    fn occluded_paste(img: &mut RgbaImage, fg: &RgbaImage, x: u32, y: u32, frac: f32) {
        paste(img, fg, x, y);
        let ow = (fg.width() as f32 * frac) as u32;
        for yy in y..y + fg.height() {
            for xx in (x + fg.width() - ow)..(x + fg.width()) {
                *img.get_pixel_mut(xx, yy) = Rgba([128, 128, 128, 255]);
            }
        }
    }

    #[test]
    fn priors_boost_by_zone() {
        let priors = PositionPriors::default();
        assert_eq!(priors.boost, 0.05);
        assert_eq!(priors.corner_fraction, 0.25);
        assert_eq!(priors.bottom_band_fraction, 0.15);
        // 512x288 image: corner zones are 128x72, band is y >= 244.8.
        let zone = |x: u32, y: u32| {
            let b = Box2::<Decoded>::new(x, y, 10, 10).expect("box fits");
            priors.boost_for(&b, 512, 288)
        };
        assert_eq!(zone(0, 0), 0.05, "top-left corner");
        assert_eq!(zone(500, 0), 0.05, "top-right corner");
        assert_eq!(zone(0, 270), 0.05, "bottom-left corner");
        assert_eq!(zone(500, 270), 0.05, "bottom-right corner");
        assert_eq!(zone(246, 270), 0.05, "bottom band, not a corner");
        assert_eq!(zone(246, 134), 0.0, "dead centre");
        // Bottom corner is both zones at once: the boost applies
        // ONCE, never doubled.
        assert_eq!(zone(500, 270), 0.05, "overlap is not doubled");
        // Half-open zones: centre exactly on the boundary is out.
        assert_eq!(zone(122, 0), 0.05, "centre 127 < 128: in");
        assert_eq!(zone(123, 0), 0.0, "centre 128 == 128: out");
        // Disabled priors boost nothing, anywhere.
        assert_eq!(
            PositionPriors::disabled().boost_for(
                &Box2::<Decoded>::new(0, 0, 10, 10).expect("box fits"),
                512,
                288
            ),
            0.0
        );
    }

    #[test]
    fn priors_invalid_values_rejected() {
        assert_eq!(
            PositionPriors::new(0.0, 0.15, 0.05),
            Err(PriorError::CornerFraction(0.0))
        );
        assert_eq!(
            PositionPriors::new(0.6, 0.15, 0.05),
            Err(PriorError::CornerFraction(0.6))
        );
        assert_eq!(
            PositionPriors::new(0.25, 0.0, 0.05),
            Err(PriorError::BottomBandFraction(0.0))
        );
        assert_eq!(
            PositionPriors::new(0.25, 0.6, 0.05),
            Err(PriorError::BottomBandFraction(0.6))
        );
        assert_eq!(
            PositionPriors::new(0.25, 0.15, 0.21),
            Err(PriorError::Boost(0.21))
        );
        assert_eq!(
            PositionPriors::new(0.25, 0.15, -0.01),
            Err(PriorError::Boost(-0.01))
        );
        // Boundary values are valid.
        assert!(PositionPriors::new(0.5, 0.5, 0.20).is_ok());
        assert!(PositionPriors::new(0.25, 0.15, 0.0).is_ok());
    }

    #[test]
    fn priors_rescue_corner_not_center() {
        // ABLATION (ADR-0089): the same occluded badge, corner vs
        // centre. Raw score ~0.78 < 0.80 threshold in both spots.
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let priors = PositionPriors::default();
        let mut corner = background(512, 288);
        occluded_paste(&mut corner, &template.image, 352, 168, 0.1);
        let mut centre = background(512, 288);
        occluded_paste(&mut centre, &template.image, 176, 84, 0.1);
        // Priors OFF: both dropped (raw below threshold).
        assert!(
            match_pack(&corner, &pack, 3)
                .expect("match runs")
                .is_empty(),
            "corner paste must not match without priors"
        );
        assert!(
            match_pack(&centre, &pack, 3)
                .expect("match runs")
                .is_empty(),
            "centre paste must not match without priors"
        );
        // Priors ON: the corner paste is rescued, the centre one
        // is still dropped — same pixels, only the position differs.
        let found = match_pack_with_priors(&corner, &pack, 3, &priors).expect("match runs");
        assert_eq!(found.len(), 1, "corner paste rescued, got {found:?}");
        let m = &found[0];
        assert!(m.score > 0.75 && m.score < 0.80, "raw score {}", m.score);
        assert_eq!(m.prior_boost, 0.05);
        assert!(m.score + m.prior_boost >= 0.80, "boosted score rescues");
        assert_eq!((m.bbox.x, m.bbox.y), (352, 168), "box {:?}", m.bbox);
        assert!((m.scale - 1.0).abs() < f32::EPSILON, "scale {}", m.scale);
        assert!(
            match_pack_with_priors(&centre, &pack, 3, &priors)
                .expect("match runs")
                .is_empty(),
            "centre paste must not be rescued by priors"
        );
    }

    #[test]
    fn priors_rescue_bottom_band() {
        // ABLATION (ADR-0089): half-scale occluded badge in the
        // bottom band — raw ~0.76 < 0.80, rescued by the band boost.
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let small = imageops::resize(&template.image, 80, 60, imageops::FilterType::Triangle);
        let priors = PositionPriors::default();
        let mut img = background(512, 288);
        occluded_paste(&mut img, &small, 216, 228, 0.1);
        assert!(
            match_pack(&img, &pack, 3).expect("match runs").is_empty(),
            "band paste must not match without priors"
        );
        let found = match_pack_with_priors(&img, &pack, 3, &priors).expect("match runs");
        assert_eq!(found.len(), 1, "band paste rescued, got {found:?}");
        let m = &found[0];
        assert!(m.score > 0.75 && m.score < 0.80, "raw score {}", m.score);
        assert_eq!(m.prior_boost, 0.05);
        assert!((m.scale - 0.5).abs() < f32::EPSILON, "scale {}", m.scale);
        assert_eq!((m.bbox.x, m.bbox.y), (216, 228), "box {:?}", m.bbox);
    }

    #[test]
    fn priors_match_is_deterministic() {
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let priors = PositionPriors::default();
        let mut img = background(512, 288);
        occluded_paste(&mut img, &template.image, 352, 168, 0.1);
        let a = match_pack_with_priors(&img, &pack, 3, &priors).expect("match runs");
        let b = match_pack_with_priors(&img, &pack, 3, &priors).expect("match runs");
        assert_eq!(a, b, "priors must not break determinism");
    }

    #[test]
    fn threshold_override_rescues_below_pack_threshold() {
        // P2-040: the occluded corner badge scores raw ~0.78 —
        // below the pack's 0.80, above a 0.75 override. Priors
        // disabled, so only the override can rescue it.
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let off = PositionPriors::disabled();
        let mut img = background(512, 288);
        occluded_paste(&mut img, &template.image, 352, 168, 0.1);
        assert!(
            match_pack_with_threshold(&img, &pack, 3, &off, 0.80)
                .expect("match runs")
                .is_empty(),
            "0.80 override must drop the occluded paste"
        );
        let found = match_pack_with_threshold(&img, &pack, 3, &off, 0.75).expect("match runs");
        assert_eq!(
            found.len(),
            1,
            "0.75 override must rescue it, got {found:?}"
        );
        let m = &found[0];
        assert!(m.score > 0.75 && m.score < 0.80, "raw score {}", m.score);
        assert_eq!(m.prior_boost, 0.0, "priors are disabled");
    }

    #[test]
    fn threshold_override_above_raw_score_drops() {
        // A clean paste scores > 0.95; an 0.99 override still
        // keeps it, but the occluded paste (~0.78) is dropped by
        // a 0.85 override.
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let off = PositionPriors::disabled();
        let mut img = background(512, 288);
        paste(&mut img, &template.image, 100, 50);
        let found = match_pack_with_threshold(&img, &pack, 3, &off, 0.99).expect("match runs");
        assert_eq!(found.len(), 1, "clean paste survives 0.99, got {found:?}");
        let mut occluded = background(512, 288);
        occluded_paste(&mut occluded, &template.image, 352, 168, 0.1);
        assert!(
            match_pack_with_threshold(&occluded, &pack, 3, &off, 0.85)
                .expect("match runs")
                .is_empty(),
            "0.85 override must drop the occluded paste"
        );
    }

    #[test]
    fn threshold_override_invalid_rejected() {
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let off = PositionPriors::disabled();
        let mut img = background(512, 288);
        paste(&mut img, &template.image, 100, 50);
        for bad in [0.0f32, -0.1, 1.5, f32::INFINITY] {
            assert_eq!(
                match_pack_with_threshold(&img, &pack, 3, &off, bad),
                Err(MatchError::Threshold(bad)),
                "override {bad} must be rejected"
            );
        }
        // NaN fails the same check but never equals itself, so
        // it needs its own assertion (PartialEq cannot compare it).
        assert!(
            matches!(match_pack_with_threshold(&img, &pack, 3, &off, f32::NAN),
                Err(MatchError::Threshold(v)) if v.is_nan())
        );
        // Boundary 1.0 is valid (the clean paste scores > 0.95
        // but below 1.0, so nothing is returned — no error).
        assert!(match_pack_with_threshold(&img, &pack, 3, &off, 1.0)
            .expect("match runs")
            .is_empty());
    }

    #[test]
    fn threshold_override_does_not_mutate_pack() {
        // The override is a what-if probe: the pack's manifest
        // thresholds stay as configured after the call.
        let pack = single_pack(&prod_pack(), "badge-ai");
        let template = &pack.templates[0];
        let off = PositionPriors::disabled();
        let mut img = background(512, 288);
        paste(&mut img, &template.image, 100, 50);
        match_pack_with_threshold(&img, &pack, 3, &off, 0.50).expect("match runs");
        assert_eq!(
            pack.templates[0].params.match_threshold, 0.8,
            "pack threshold must stay 0.80 after an override run"
        );
    }
}
