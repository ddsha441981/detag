//! In-house diffusion fallback (P2-047, ADR-0109, FR-D-02, FR-D-05,
//! FR-D-06): deterministic Telea-style (fast-marching) inpainting
//! in pure Rust — no model, no ONNX runtime.
//!
//! The fallback runs when LaMa is unavailable (no model file, no
//! runtime): it fills the masked region by marching inward from
//! the known boundary (Telea 2004), each pixel a weighted average
//! of already-filled neighbours. It is deterministic (FR-D-06):
//! fixed march order, fixed arithmetic, no RNG, single-threaded —
//! the same input twice is bit-identical.
//!
//! The composite rule is the P2-045 one: model/fallback pixels
//! inside the mask, original pixels outside — bit-exact outside
//! the mask by construction, so the quality policy §2 floors on
//! UNMASKED pixels (SSIM >= 0.98, PSNR >= 38 dB) hold trivially
//! for any fill. The honest gate is on the MASKED region
//! ([`TeleaInpainter::inpaint_assessed`]): with ground truth
//! (tests / eval) the masked PSNR/SSIM must clear the floors;
//! without ground truth (production — there is no clean original
//! to compare against) the gate is the hole geometry: a hole
//! whose deepest pixel is farther than
//! [`FallbackConfig::max_fill_distance_px`] from known content,
//! or whose boundary ring is more textured than
//! [`FallbackConfig::max_boundary_stddev`], honestly
//! [`FallbackOutcome::QualityFail`]s instead of shipping a
//! smooth blur over content the filler cannot reproduce (the
//! quality policy §4 doctrine: a job that cannot pass gates
//! fails as `quality_failed` with the report attached — never a
//! silent degrade).
//!
//! No production caller yet (the pipeline wires the backend
//! choice in P2-052; the parse-only precedent) — the fallback is
//! proven by the unit tests here and the integration test in
//! `tests/fallback.rs`. It exposes the same
//! `inpaint(&RgbImage, &GrayImage)` shape as
//! [`crate::inpaint::LamaInpainter::inpaint`], so P2-052 can pass
//! it as the tile function once `execute_tile_plan` is
//! generalized over the error type (it currently fixes the tile
//! fn's error at `InpaintError`).

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use image::{GrayImage, Rgb, RgbImage};
use thiserror::Error;

use crate::metrics::{psnr_masked, ssim_masked, MetricsError, MASK_THRESHOLD};

/// Default neighbour search radius in px (ADR-0109 §2): the
/// Telea ball around each filled pixel. 5 is the OpenCV Telea
/// default and the probe's measured pick (radius 3 vs 5, §3).
pub const DEFAULT_RADIUS: u32 = 5;

/// Default max fill distance in px (ADR-0109 §4): a hole whose
/// deepest pixel sits farther than this from known content fails
/// closed — the fill that far in is a heavily-smoothed guess.
/// 64 admits every realistic mark (the flat 40x20 hole is 10 px
/// deep, the 600x40 strip 20 px, the noisy 120x60 mark 30 px)
/// and refuses the 224-tall full-width band (112 px deep).
pub const DEFAULT_MAX_FILL_DISTANCE_PX: f32 = 64.0;

/// Default max boundary-ring stddev in grey levels (ADR-0109
/// §4): the known ring around the mask must be at most this
/// textured, else the smooth fill cannot reproduce the content
/// and honestly fails. 16 sits in the measured gap (flat /
/// strip fixtures ~1, noisy fixture ~60 — §3).
pub const DEFAULT_MAX_BOUNDARY_STDDEV: f32 = 16.0;

/// Masked-region PSNR floor in dB (quality policy §2, the
/// P2-045 bar): the ground-truth leg of the honest gate.
pub const PSNR_FLOOR_DB: f32 = 38.0;

/// Masked-region SSIM floor (quality policy §2): the
/// ground-truth leg of the honest gate.
pub const SSIM_FLOOR: f32 = 0.98;

/// Boundary-ring width in px for the texture measurement
/// (ADR-0109 §4): known pixels within this Chebyshev distance
/// of a masked pixel.
pub const BOUNDARY_RING_PX: u32 = 2;

/// Failures of the fallback inpainter.
#[derive(Debug, Error)]
pub enum FallbackError {
    /// The input image has a zero dimension.
    #[error("cannot inpaint an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The mask dimensions differ from the image dimensions.
    #[error("mask {0}x{1} does not match image {2}x{3}")]
    ShapeMismatch(u32, u32, u32, u32),
    /// The fallback config breaks a structural invariant.
    #[error("invalid fallback config: {0}")]
    InvalidConfig(String),
    /// The mask covers the whole image — no known pixels to
    /// inpaint from (fail closed, never invent content from
    /// nothing).
    #[error("mask covers the whole image — no known pixels to inpaint from")]
    NoKnownPixels,
    /// A quality metric failed to compute.
    #[error("metric error: {0}")]
    Metrics(#[from] MetricsError),
}

/// Configuration for the fallback inpainter (P2-047, ADR-0109).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FallbackConfig {
    /// Neighbour search radius in px (1..=16). Larger sees
    /// more context per pixel; smaller stays closer to the
    /// marching front.
    pub radius: u32,
    /// Fail-closed when the deepest hole pixel is farther than
    /// this (px) from known content.
    pub max_fill_distance_px: f32,
    /// Fail-closed when the known ring around the mask is more
    /// textured than this (grey-level stddev).
    pub max_boundary_stddev: f32,
    /// Masked-region PSNR floor in dB (ground-truth leg).
    pub psnr_floor_db: f32,
    /// Masked-region SSIM floor (ground-truth leg).
    pub ssim_floor: f32,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            radius: DEFAULT_RADIUS,
            max_fill_distance_px: DEFAULT_MAX_FILL_DISTANCE_PX,
            max_boundary_stddev: DEFAULT_MAX_BOUNDARY_STDDEV,
            psnr_floor_db: PSNR_FLOOR_DB,
            ssim_floor: SSIM_FLOOR,
        }
    }
}

impl FallbackConfig {
    /// Fail closed on out-of-range knobs (the `TextDetConfig`
    /// shape): a range never lands unvalidated.
    pub fn validate(&self) -> Result<(), FallbackError> {
        if self.radius == 0 || self.radius > 16 {
            return Err(FallbackError::InvalidConfig(format!(
                "radius {} outside 1..=16",
                self.radius
            )));
        }
        if !self.max_fill_distance_px.is_finite() || self.max_fill_distance_px <= 0.0 {
            return Err(FallbackError::InvalidConfig(format!(
                "max_fill_distance_px {} must be > 0",
                self.max_fill_distance_px
            )));
        }
        if !self.max_boundary_stddev.is_finite() || self.max_boundary_stddev < 0.0 {
            return Err(FallbackError::InvalidConfig(format!(
                "max_boundary_stddev {} must be >= 0",
                self.max_boundary_stddev
            )));
        }
        if !self.psnr_floor_db.is_finite()
            || self.psnr_floor_db <= 0.0
            || self.psnr_floor_db > 100.0
        {
            return Err(FallbackError::InvalidConfig(format!(
                "psnr_floor_db {} outside (0, 100]",
                self.psnr_floor_db
            )));
        }
        if !self.ssim_floor.is_finite() || self.ssim_floor <= 0.0 || self.ssim_floor > 1.0 {
            return Err(FallbackError::InvalidConfig(format!(
                "ssim_floor {} outside (0, 1]",
                self.ssim_floor
            )));
        }
        Ok(())
    }
}

/// The honest quality verdict of a fallback fill (P2-047 AC:
/// "fallback passes floors or honestly quality_fails").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackOutcome {
    /// The fill cleared every applicable floor.
    Pass,
    /// The fill did NOT clear a floor — the reason names the
    /// failed check and the measured values, so the pipeline
    /// (quality policy §4) can fail the job as `quality_failed`
    /// with the report attached instead of shipping the fill.
    QualityFail {
        /// What failed and by how much.
        reason: String,
    },
}

/// The quality assessment of one fallback fill.
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackAssessment {
    /// Masked-region PSNR vs ground truth in dB — `None` when
    /// no ground truth was supplied (production).
    pub psnr_masked: Option<f32>,
    /// Masked-region SSIM vs ground truth — `None` when no
    /// ground truth was supplied (production).
    pub ssim_masked: Option<f32>,
    /// Deepest hole pixel's distance to known content in px
    /// (the FMM arrival time; 0 when the mask is empty).
    pub max_fill_distance_px: f32,
    /// Grey-level stddev of the known ring around the mask (0
    /// when the mask is empty).
    pub boundary_stddev: f32,
    /// The verdict.
    pub outcome: FallbackOutcome,
}

/// One entry of the fast-marching heap: smallest distance pops
/// first; ties break by smallest row, then smallest column, so
/// the march order is fully deterministic (FR-D-06). Distances
/// are non-negative and finite, so the `u32` bit pattern orders
/// exactly like the float.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct MarchEntry {
    dist_bits: Reverse<u32>,
    y: Reverse<u32>,
    x: Reverse<u32>,
}

/// The Eikonal update for one pixel (fast-marching, grid step
/// 1): the arrival time from the solved 4-neighbours — the
/// standard quadratic solve when both axes have a solved
/// neighbour, `min + 1` otherwise, infinity when none is solved
/// yet. `solved` marks originally-known pixels (T = 0) and
/// already-accepted pixels.
fn eikonal(dist: &[f32], solved: &[bool], w: usize, h: usize, x: usize, y: usize) -> f32 {
    let idx = y * w + x;
    let mut a = f32::INFINITY;
    let mut b = f32::INFINITY;
    if x > 0 && solved[idx - 1] {
        a = a.min(dist[idx - 1]);
    }
    if x + 1 < w && solved[idx + 1] {
        a = a.min(dist[idx + 1]);
    }
    if y > 0 && solved[idx - w] {
        b = b.min(dist[idx - w]);
    }
    if y + 1 < h && solved[idx + w] {
        b = b.min(dist[idx + w]);
    }
    if a.is_infinite() && b.is_infinite() {
        return f32::INFINITY;
    }
    if a.is_infinite() {
        return b + 1.0;
    }
    if b.is_infinite() {
        return a + 1.0;
    }
    let d = (a - b).abs();
    if d >= 1.0 {
        a.min(b) + 1.0
    } else {
        (a + b + (2.0 - d * d).max(0.0).sqrt()) / 2.0
    }
}

/// The fast-marching distance field of a mask: T = 0 on known
/// pixels, the Eikonal arrival time on masked pixels
/// (infinity only when the mask covers the whole image — no
/// known pixel exists to march from).
fn distance_field(mask: &GrayImage) -> Vec<f32> {
    let (w, h) = mask.dimensions();
    let (w, h) = (w as usize, h as usize);
    let n = w * h;
    let mut dist = vec![f32::INFINITY; n];
    let mut solved = vec![false; n];
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x as u32, y as u32)[0] < MASK_THRESHOLD {
                dist[y * w + x] = 0.0;
                solved[y * w + x] = true;
            }
        }
    }
    let mut heap = BinaryHeap::new();
    let push = |heap: &mut BinaryHeap<MarchEntry>, dist: &[f32], x: usize, y: usize| {
        heap.push(MarchEntry {
            dist_bits: Reverse(dist[y * w + x].to_bits()),
            y: Reverse(y as u32),
            x: Reverse(x as u32),
        });
    };
    // Seed: unknown pixels with a solved 4-neighbour.
    for y in 0..h {
        for x in 0..w {
            if solved[y * w + x] {
                continue;
            }
            let t = eikonal(&dist, &solved, w, h, x, y);
            if t.is_finite() {
                dist[y * w + x] = t;
                push(&mut heap, &dist, x, y);
            }
        }
    }
    // March: pop the smallest T (final on pop — FMM), relax its
    // unknown 4-neighbours.
    while let Some(entry) = heap.pop() {
        let (x, y) = (entry.x.0 as usize, entry.y.0 as usize);
        let idx = y * w + x;
        if solved[idx] {
            continue; // stale entry: a better T arrived later
        }
        solved[idx] = true;
        let neighbours = [
            (x.wrapping_sub(1), y, x > 0),
            (x + 1, y, x + 1 < w),
            (x, y.wrapping_sub(1), y > 0),
            (x, y + 1, y + 1 < h),
        ];
        for (nx, ny, inside) in neighbours {
            if !inside {
                continue;
            }
            let nidx = ny * w + nx;
            if solved[nidx] {
                continue;
            }
            let t = eikonal(&dist, &solved, w, h, nx, ny);
            if t.is_finite() && t < dist[nidx] {
                dist[nidx] = t;
                push(&mut heap, &dist, nx, ny);
            }
        }
    }
    dist
}

fn check_pair(image: &RgbImage, mask: &GrayImage) -> Result<(), FallbackError> {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return Err(FallbackError::EmptyImage(w, h));
    }
    let (mw, mh) = mask.dimensions();
    if (mw, mh) != (w, h) {
        return Err(FallbackError::ShapeMismatch(mw, mh, w, h));
    }
    Ok(())
}

/// The deepest hole pixel's distance to known content in px
/// (the FMM arrival time; 0 when the mask is empty). Returns
/// `f32::INFINITY` when the mask covers the whole image — no
/// known pixels exist to measure from. P2-052's `choose_backend`
/// reads this without running the fill.
pub fn hole_max_distance(mask: &GrayImage) -> Result<f32, FallbackError> {
    let (w, h) = mask.dimensions();
    if w == 0 || h == 0 {
        return Err(FallbackError::EmptyImage(w, h));
    }
    let dist = distance_field(mask);
    let mut max = 0.0f32;
    for (i, px) in mask.pixels().enumerate() {
        if px[0] >= MASK_THRESHOLD {
            max = max.max(dist[i]);
        }
    }
    Ok(max)
}

/// Grey-level stddev of the known ring around the mask (known
/// pixels within [`BOUNDARY_RING_PX`] Chebyshev distance of a
/// masked pixel; 0 when the mask is empty or the ring is empty).
/// P2-052's `choose_backend` reads this without running the
/// fill.
pub fn boundary_stddev(image: &RgbImage, mask: &GrayImage) -> Result<f32, FallbackError> {
    check_pair(image, mask)?;
    let (w, h) = image.dimensions();
    let (w, h) = (w as usize, h as usize);
    let gray = image::imageops::grayscale(image);
    let ring = BOUNDARY_RING_PX as i32;
    let mut in_ring = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x as u32, y as u32)[0] < MASK_THRESHOLD {
                continue;
            }
            for dy in -ring..=ring {
                for dx in -ring..=ring {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    let nidx = ny as usize * w + nx as usize;
                    if mask.get_pixel(nx as u32, ny as u32)[0] < MASK_THRESHOLD {
                        in_ring[nidx] = true;
                    }
                }
            }
        }
    }
    let mut n: u64 = 0;
    let mut sum: f64 = 0.0;
    let mut sum_sq: f64 = 0.0;
    for (i, px) in gray.pixels().enumerate() {
        if !in_ring[i] {
            continue;
        }
        let v = px[0] as f64;
        n += 1;
        sum += v;
        sum_sq += v * v;
    }
    if n == 0 {
        return Ok(0.0);
    }
    let mean = sum / n as f64;
    let var = (sum_sq / n as f64 - mean * mean).max(0.0);
    Ok(var.sqrt() as f32)
}

/// Fill the masked region of one image (Telea march + weighted
/// average), returning the composited image and the max fill
/// distance. The fill order is the distance field's order —
/// (T, y, x) — which is exactly the single-pass march order
/// (a pixel's fill uses only neighbours with smaller T, i.e.
/// already filled when its turn comes), so the two-phase form
/// is the Telea algorithm, not an approximation of it.
fn fill(
    image: &RgbImage,
    mask: &GrayImage,
    config: &FallbackConfig,
) -> Result<(RgbImage, f32), FallbackError> {
    let (w, h) = image.dimensions();
    let (w, h) = (w as usize, h as usize);
    // Fail closed when there is nothing to inpaint from.
    if !mask.pixels().any(|px| px[0] < MASK_THRESHOLD) {
        return Err(FallbackError::NoKnownPixels);
    }
    let dist = distance_field(mask);
    let mut max_dist = 0.0f32;
    for (i, px) in mask.pixels().enumerate() {
        if px[0] >= MASK_THRESHOLD {
            max_dist = max_dist.max(dist[i]);
        }
    }
    // Working buffer (f32 per channel) + solved flags.
    let mut work = vec![[0.0f32; 3]; w * h];
    for (i, px) in image.pixels().enumerate() {
        work[i] = [px[0] as f32, px[1] as f32, px[2] as f32];
    }
    let mut solved = vec![false; w * h];
    for (i, px) in mask.pixels().enumerate() {
        solved[i] = px[0] < MASK_THRESHOLD;
    }
    // Fill order: increasing (T, y, x).
    let mut order: Vec<(u32, u32, u32)> = Vec::new();
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x as u32, y as u32)[0] >= MASK_THRESHOLD {
                order.push((dist[y * w + x].to_bits(), y as u32, x as u32));
            }
        }
    }
    // Bit patterns of non-negative finite floats order like the
    // floats, so this sort is the (T, y, x) order.
    order.sort_unstable();
    let r = config.radius as i32;
    for (bits, y, x) in order {
        let tp = f32::from_bits(bits);
        let (x, y) = (x as i32, y as i32);
        let mut wsum = 0.0f64;
        let mut vsum = [0.0f64; 3];
        for dy in -r..=r {
            for dx in -r..=r {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = x + dx;
                let ny = y + dy;
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let nidx = ny as usize * w + nx as usize;
                if !solved[nidx] {
                    continue;
                }
                // Telea weights: dst favours close neighbours,
                // lev favours neighbours on a similar arrival
                // time (the marching front).
                let d2 = (dx * dx + dy * dy) as f32;
                let dst_w = 1.0f32 / d2;
                let lev_w = 1.0f32 / (1.0f32 + (tp - dist[nidx]).abs());
                let wgt = (dst_w * lev_w) as f64;
                wsum += wgt;
                for c in 0..3 {
                    vsum[c] += wgt * work[nidx][c] as f64;
                }
            }
        }
        let idx = y as usize * w + x as usize;
        if wsum > 0.0 {
            // A finite T guarantees a solved 4-neighbour with a
            // smaller T (the march's own argument), so `wsum >
            // 0` always holds with radius >= 1; the guard only
            // keeps a release build from dividing by zero if
            // that invariant ever broke.
            for c in 0..3 {
                work[idx][c] = (vsum[c] / wsum) as f32;
            }
        }
        solved[idx] = true;
    }
    // Composite: filled values inside the mask, original pixels
    // outside (bit-exact, the P2-045 rule).
    let mut out = RgbImage::new(w as u32, h as u32);
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let px = if mask.get_pixel(x as u32, y as u32)[0] >= MASK_THRESHOLD {
                let v = work[idx];
                Rgb([
                    v[0].clamp(0.0, 255.0).round() as u8,
                    v[1].clamp(0.0, 255.0).round() as u8,
                    v[2].clamp(0.0, 255.0).round() as u8,
                ])
            } else {
                *image.get_pixel(x as u32, y as u32)
            };
            out.put_pixel(x as u32, y as u32, px);
        }
    }
    Ok((out, max_dist))
}

/// The Telea fallback inpainter: pure Rust, no model, no
/// runtime — the backend that runs when LaMa is unavailable.
pub struct TeleaInpainter {
    config: FallbackConfig,
}

impl TeleaInpainter {
    /// Build with the given config (validated; fail closed).
    pub fn new(config: FallbackConfig) -> Result<Self, FallbackError> {
        config.validate()?;
        Ok(Self { config })
    }

    /// The config this inpainter runs with.
    pub fn config(&self) -> FallbackConfig {
        self.config
    }

    /// Inpaint the masked region of one RGB image: `mask >= 128`
    /// means remove. Returns the composited image at the original
    /// size — filled pixels inside the mask, original pixels
    /// outside (bit-exact outside by construction). An empty
    /// mask returns the image unchanged (nothing to fill).
    pub fn inpaint(&self, image: &RgbImage, mask: &GrayImage) -> Result<RgbImage, FallbackError> {
        self.config.validate()?;
        check_pair(image, mask)?;
        let (out, _) = fill(image, mask, &self.config)?;
        Ok(out)
    }

    /// Inpaint + honestly assess: the fill plus the
    /// [`FallbackAssessment`] (geometry always; masked PSNR/SSIM
    /// only when `ground_truth` is supplied). The pipeline
    /// (quality policy §4) treats a `QualityFail` outcome as a
    /// `quality_failed` job with this report attached — it never
    /// ships the fill as if it had passed.
    pub fn inpaint_assessed(
        &self,
        image: &RgbImage,
        mask: &GrayImage,
        ground_truth: Option<&RgbImage>,
    ) -> Result<(RgbImage, FallbackAssessment), FallbackError> {
        self.config.validate()?;
        check_pair(image, mask)?;
        let (out, max_dist) = fill(image, mask, &self.config)?;
        let ring_stddev = boundary_stddev(image, mask)?;
        let has_mask = mask.pixels().any(|px| px[0] >= MASK_THRESHOLD);
        let (psnr, ssim) = match (ground_truth, has_mask) {
            (Some(gt), true) => {
                if gt.dimensions() != image.dimensions() {
                    return Err(FallbackError::ShapeMismatch(
                        gt.width(),
                        gt.height(),
                        image.width(),
                        image.height(),
                    ));
                }
                let out_gray = image::imageops::grayscale(&out);
                let gt_gray = image::imageops::grayscale(gt);
                (
                    Some(psnr_masked(&out_gray, &gt_gray, mask)?),
                    Some(ssim_masked(&out_gray, &gt_gray, mask)?),
                )
            }
            _ => (None, None),
        };
        // Geometry first (it needs no ground truth), then the
        // ground-truth metrics when they exist.
        let mut outcome = FallbackOutcome::Pass;
        if max_dist > self.config.max_fill_distance_px {
            outcome = FallbackOutcome::QualityFail {
                reason: format!(
                    "hole too wide: deepest pixel {max_dist:.1} px from known content (max {:.1})",
                    self.config.max_fill_distance_px
                ),
            };
        } else if ring_stddev > self.config.max_boundary_stddev {
            outcome = FallbackOutcome::QualityFail {
                reason: format!(
                    "boundary too textured: ring stddev {ring_stddev:.1} (max {:.1}) — smooth fill cannot reproduce texture",
                    self.config.max_boundary_stddev
                ),
            };
        } else if let (Some(p), Some(s)) = (psnr, ssim) {
            if p < self.config.psnr_floor_db {
                outcome = FallbackOutcome::QualityFail {
                    reason: format!(
                        "masked PSNR {p:.2} dB < floor {:.1} dB",
                        self.config.psnr_floor_db
                    ),
                };
            } else if s < self.config.ssim_floor {
                outcome = FallbackOutcome::QualityFail {
                    reason: format!("masked SSIM {s:.4} < floor {:.2}", self.config.ssim_floor),
                };
            }
        }
        Ok((
            out,
            FallbackAssessment {
                psnr_masked: psnr,
                ssim_masked: ssim,
                max_fill_distance_px: max_dist,
                boundary_stddev: ring_stddev,
                outcome,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma, Rgb, RgbImage};

    fn cfg() -> FallbackConfig {
        FallbackConfig::default()
    }

    fn inpainter() -> TeleaInpainter {
        TeleaInpainter::new(cfg()).expect("default config is valid")
    }

    /// Flat grey image + a hole: the fill must reproduce the
    /// flat value exactly (a weighted average of identical
    /// values is that value).
    fn flat_image(v: u8, w: u32, h: u32) -> RgbImage {
        RgbImage::from_pixel(w, h, Rgb([v, v, v]))
    }

    /// The flat-gradient fixture, the P2-045 construction
    /// (vertical gradient 110 → 150, 40x20 mark at
    /// (236,246)–(276,266) set to grey 40). Returns (clean,
    /// marked, mask).
    fn flat_fixture() -> (RgbImage, RgbImage, GrayImage) {
        let mut clean = RgbImage::new(512, 512);
        for y in 0..512 {
            let v = (110.0 + 40.0 * y as f32 / 511.0) as u8;
            for x in 0..512 {
                clean.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let mut marked = clean.clone();
        let mut mask = GrayImage::new(512, 512);
        for y in 246..266 {
            for x in 236..276 {
                marked.put_pixel(x, y, Rgb([40, 40, 40]));
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        (clean, marked, mask)
    }

    /// The noisy fixture, the P2-045 construction: the repo's
    /// clean 512 PNG with a 120x60 dark mark at
    /// (200,220)–(320,280). Returns (clean, marked, mask).
    fn noisy_fixture() -> (RgbImage, RgbImage, GrayImage) {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("images")
            .join("img-512-png-clean.png");
        let bytes = std::fs::read(&path).expect("read clean fixture");
        let clean = image::load_from_memory(&bytes)
            .expect("decode clean fixture")
            .to_rgb8();
        assert_eq!(clean.dimensions(), (512, 512));
        let mut marked = clean.clone();
        let mut mask = GrayImage::new(512, 512);
        for y in 220..280 {
            for x in 200..320 {
                marked.put_pixel(x, y, Rgb([40, 40, 40]));
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        (clean, marked, mask)
    }

    /// The band fixture, the P2-046 construction that gates the
    /// MODEL not the engine: flat-gradient 1024 with a 224-tall
    /// full-width band — the fallback's max-distance gate must
    /// refuse it honestly (deepest pixel 112 px from content).
    fn band_fixture() -> (RgbImage, RgbImage, GrayImage) {
        let mut clean = RgbImage::new(1024, 1024);
        for y in 0..1024 {
            let v = (110.0 + 40.0 * y as f32 / 1023.0) as u8;
            for x in 0..1024 {
                clean.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let mut marked = clean.clone();
        let mut mask = GrayImage::new(1024, 1024);
        for y in 400..624 {
            for x in 0..1024 {
                marked.put_pixel(x, y, Rgb([40, 40, 40]));
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        (clean, marked, mask)
    }

    #[test]
    fn config_defaults_and_validation() {
        let c = FallbackConfig::default();
        assert_eq!(c.radius, DEFAULT_RADIUS);
        assert_eq!(c.max_fill_distance_px, DEFAULT_MAX_FILL_DISTANCE_PX);
        assert_eq!(c.max_boundary_stddev, DEFAULT_MAX_BOUNDARY_STDDEV);
        assert_eq!(c.psnr_floor_db, PSNR_FLOOR_DB);
        assert_eq!(c.ssim_floor, SSIM_FLOOR);
        assert!(c.validate().is_ok());
        assert!(TeleaInpainter::new(c).is_ok());
        for bad in [
            FallbackConfig { radius: 0, ..c },
            FallbackConfig { radius: 17, ..c },
            FallbackConfig {
                max_fill_distance_px: 0.0,
                ..c
            },
            FallbackConfig {
                max_fill_distance_px: f32::NAN,
                ..c
            },
            FallbackConfig {
                max_boundary_stddev: -1.0,
                ..c
            },
            FallbackConfig {
                psnr_floor_db: 0.0,
                ..c
            },
            FallbackConfig {
                psnr_floor_db: 101.0,
                ..c
            },
            FallbackConfig {
                ssim_floor: 0.0,
                ..c
            },
            FallbackConfig {
                ssim_floor: 1.01,
                ..c
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?} must be rejected");
            assert!(TeleaInpainter::new(bad).is_err());
        }
    }

    #[test]
    fn flat_fill_is_exact() {
        // A weighted average of identical values is that value —
        // the fill of a flat image must be exact, whatever the
        // hole shape (a rectangle + a diagonal stripe here).
        let image = flat_image(200, 64, 64);
        let mut mask = GrayImage::new(64, 64);
        for y in 20..40 {
            for x in 10..50 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        for i in 0..64 {
            mask.put_pixel(i, i, Luma([255]));
        }
        let out = inpainter().inpaint(&image, &mask).expect("inpaint");
        assert_eq!(out.dimensions(), (64, 64));
        for (x, y, px) in out.enumerate_pixels() {
            assert_eq!(
                *px,
                Rgb([200, 200, 200]),
                "pixel ({x},{y}) must stay flat 200"
            );
        }
    }

    #[test]
    fn outside_mask_is_bit_exact_on_a_pattern() {
        // A patterned image (x/y checker-ish gradient) + an
        // irregular mask: every unmasked pixel must survive
        // byte-for-byte (the property test the spec asks for).
        let mut image = RgbImage::new(96, 96);
        for y in 0..96 {
            for x in 0..96 {
                image.put_pixel(
                    x,
                    y,
                    Rgb([((x * 5) % 256) as u8, ((y * 7) % 256) as u8, 128]),
                );
            }
        }
        let mut mask = GrayImage::new(96, 96);
        for y in 0..96 {
            for x in 0..96 {
                // An irregular blob: a disc + a thin diagonal.
                let dx = x as i32 - 48;
                let dy = y as i32 - 48;
                if dx * dx + dy * dy < 900 || (x as i32 - y as i32).abs() < 2 {
                    mask.put_pixel(x, y, Luma([255]));
                }
            }
        }
        let out = inpainter().inpaint(&image, &mask).expect("inpaint");
        for y in 0..96 {
            for x in 0..96 {
                if mask.get_pixel(x, y)[0] < 128 {
                    assert_eq!(
                        out.get_pixel(x, y),
                        image.get_pixel(x, y),
                        "unmasked pixel ({x},{y}) must be bit-exact"
                    );
                }
            }
        }
        // And the hole is actually filled (no marked pixel keeps
        // its original value where the fill should differ — the
        // disc centre must not be the original pattern value).
        assert_ne!(
            out.get_pixel(48, 48),
            image.get_pixel(48, 48),
            "the hole centre must be filled, not left as the original"
        );
    }

    #[test]
    fn determinism_double_run_is_bit_identical() {
        // FR-D-06: the same input twice is bit-identical (the
        // P2-051 gate's rehearsal for the fallback leg).
        let (clean, marked, mask) = flat_fixture();
        let _ = clean;
        let t = inpainter();
        let out1 = t.inpaint(&marked, &mask).expect("first inpaint");
        let out2 = t.inpaint(&marked, &mask).expect("second inpaint");
        assert_eq!(out1, out2, "same input twice must be bit-identical");
    }

    #[test]
    fn empty_mask_returns_the_image_unchanged() {
        let image = flat_image(77, 32, 32);
        let mask = GrayImage::new(32, 32);
        let out = inpainter().inpaint(&image, &mask).expect("inpaint");
        assert_eq!(out, image, "nothing to fill — the image is unchanged");
        let (out, assessment) = inpainter()
            .inpaint_assessed(&image, &mask, None)
            .expect("assessed");
        assert_eq!(out, image);
        assert_eq!(assessment.max_fill_distance_px, 0.0);
        assert_eq!(assessment.boundary_stddev, 0.0);
        assert_eq!(assessment.psnr_masked, None);
        assert_eq!(assessment.outcome, FallbackOutcome::Pass);
    }

    #[test]
    fn full_mask_fails_closed() {
        let image = flat_image(200, 16, 16);
        let mask = GrayImage::from_pixel(16, 16, Luma([255]));
        assert!(matches!(
            inpainter().inpaint(&image, &mask),
            Err(FallbackError::NoKnownPixels)
        ));
        assert_eq!(hole_max_distance(&mask).expect("distance"), f32::INFINITY);
    }

    #[test]
    fn shape_mismatch_and_empty_image_fail_closed() {
        let image = RgbImage::new(64, 64);
        let wrong_mask = GrayImage::new(32, 64);
        assert!(matches!(
            inpainter().inpaint(&image, &wrong_mask),
            Err(FallbackError::ShapeMismatch(32, 64, 64, 64))
        ));
        let empty = RgbImage::new(0, 0);
        let empty_mask = GrayImage::new(0, 0);
        assert!(matches!(
            inpainter().inpaint(&empty, &empty_mask),
            Err(FallbackError::EmptyImage(0, 0))
        ));
        assert!(matches!(
            hole_max_distance(&empty_mask),
            Err(FallbackError::EmptyImage(0, 0))
        ));
    }

    #[test]
    fn flat_fixture_passes_the_floors() {
        // The AC gate (ADR-0109 §3): on the flat-gradient
        // fixture the fallback's masked PSNR clears the 38 dB
        // bar and the outcome is Pass.
        let (clean, marked, mask) = flat_fixture();
        let (out, assessment) = inpainter()
            .inpaint_assessed(&marked, &mask, Some(&clean))
            .expect("assessed");
        assert_eq!(out.dimensions(), (512, 512));
        for y in 0..512 {
            for x in 0..512 {
                if mask.get_pixel(x, y)[0] < 128 {
                    assert_eq!(
                        out.get_pixel(x, y),
                        marked.get_pixel(x, y),
                        "unmasked pixel ({x},{y}) must be bit-exact"
                    );
                }
            }
        }
        let psnr = assessment.psnr_masked.expect("psnr with ground truth");
        let ssim = assessment.ssim_masked.expect("ssim with ground truth");
        eprintln!(
            "flat fixture: masked PSNR {psnr:.2} dB (bar {PSNR_FLOOR_DB}), masked SSIM {ssim:.4} (floor {SSIM_FLOOR}), max distance {:.1} px, ring stddev {:.2}",
            assessment.max_fill_distance_px, assessment.boundary_stddev
        );
        assert_eq!(assessment.outcome, FallbackOutcome::Pass);
        assert!(
            psnr >= PSNR_FLOOR_DB,
            "flat-fixture masked PSNR {psnr:.2} dB < bar {PSNR_FLOOR_DB} dB"
        );
        assert!(
            ssim >= SSIM_FLOOR,
            "flat-fixture masked SSIM {ssim:.4} < floor {SSIM_FLOOR}"
        );
    }

    #[test]
    fn noisy_fixture_honestly_quality_fails() {
        // The honest-fail leg (ADR-0109 §4): on the noisy
        // fixture the smooth Telea fill cannot reproduce the
        // texture, so the assessment must say so — with the
        // measured reason — instead of passing a blur.
        let (clean, marked, mask) = noisy_fixture();
        let (out, assessment) = inpainter()
            .inpaint_assessed(&marked, &mask, Some(&clean))
            .expect("assessed");
        assert_eq!(out.dimensions(), (512, 512));
        let psnr = assessment.psnr_masked.expect("psnr with ground truth");
        eprintln!(
            "noisy fixture: masked PSNR {psnr:.2} dB (measured, not gated), max distance {:.1} px, ring stddev {:.2}, outcome {:?}",
            assessment.max_fill_distance_px, assessment.boundary_stddev, assessment.outcome
        );
        assert!(
            matches!(assessment.outcome, FallbackOutcome::QualityFail { .. }),
            "noisy fixture must honestly quality_fail, got {:?}",
            assessment.outcome
        );
        if let FallbackOutcome::QualityFail { reason } = &assessment.outcome {
            assert!(
                reason.contains("textured"),
                "the fail reason must name the texture check: {reason}"
            );
        }
    }

    #[test]
    fn wide_band_honestly_quality_fails() {
        // The honest-fail leg (ADR-0109 §4): the 224-tall band's
        // deepest pixel sits 112 px from known content — past
        // the 64 px max — so the assessment refuses it even
        // though the gradient is flat (the P2-046 yardstick
        // principle: the band would gate the filler, not the
        // geometry, if the distance check did not exist).
        let (clean, marked, mask) = band_fixture();
        let (_, assessment) = inpainter()
            .inpaint_assessed(&marked, &mask, Some(&clean))
            .expect("assessed");
        eprintln!(
            "band fixture: max distance {:.1} px (max {:.1}), ring stddev {:.2}, outcome {:?}",
            assessment.max_fill_distance_px,
            DEFAULT_MAX_FILL_DISTANCE_PX,
            assessment.boundary_stddev,
            assessment.outcome
        );
        assert!(
            assessment.max_fill_distance_px > DEFAULT_MAX_FILL_DISTANCE_PX,
            "the band's deepest pixel must exceed the max distance"
        );
        assert!(
            matches!(assessment.outcome, FallbackOutcome::QualityFail { .. }),
            "the band must honestly quality_fail, got {:?}",
            assessment.outcome
        );
        if let FallbackOutcome::QualityFail { reason } = &assessment.outcome {
            assert!(
                reason.contains("too wide"),
                "the fail reason must name the width check: {reason}"
            );
        }
    }
}
