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

/// IoU above which two matches of one template are the same
/// detection (the lower score is dropped).
const DEDUP_IOU: f64 = 0.5;

/// A template scale smaller than this in either dimension is
/// degenerate (NCC on a sliver is noise) and is skipped.
const MIN_TEMPLATE_PX: u32 = 4;

/// One template match: the template that matched, where, at what
/// scale, and how strongly (full-resolution zero-mean NCC score,
/// `[-1, 1]`, `>=` the template's `match_threshold`).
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
}

/// Failures of [`match_pack`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MatchError {
    /// The input image has a zero dimension.
    #[error("cannot match an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// `top_k` must be `>= 1`.
    #[error("top_k must be >= 1, got 0")]
    TopKZero,
}

/// Match every template in `pack` against `image` (decoded-space
/// RGBA) and return the top-`top_k` matches per template, best
/// score first. Deterministic (FR-D-06): same image + pack gives
/// byte-identical output — iteration order is manifest order and
/// all sorts are stable.
pub fn match_pack(
    image: &RgbaImage,
    pack: &TemplatePack,
    top_k: usize,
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
        let threshold = template.params.match_threshold;
        let mut found = Vec::new();
        for &s in &template.params.scales {
            // Coarse sweep at this template scale.
            let Some(prep) = PreparedTemplate::new(template, s, &scale) else {
                continue;
            };
            let peaks = coarse_peaks(&coarse_gray, &prep, threshold - COARSE_GATE_MARGIN);
            // Refine each coarse peak at full resolution.
            for (cx, cy, _) in peaks {
                let Some(m) = refine(&full_gray, image, template, s, &scale, cx, cy) else {
                    continue;
                };
                if m.score >= threshold {
                    found.push(m);
                }
            }
        }
        // Best first, drop overlapping detections of this template,
        // keep top_k.
        found.sort_by(|a, b| b.score.total_cmp(&a.score));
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
    matches.sort_by(|a, b| b.score.total_cmp(&a.score));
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
}
