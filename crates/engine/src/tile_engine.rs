//! Tile engine (P2-046, ADR-0108, FR-D-02, FR-D-05, FR-D-06):
//! execute a [`TilePlan`] (P2-016) through the LaMa inpainter
//! (P2-045).
//!
//! Pipeline: for each tile of the plan, pad the tile rect with
//! surrounding image context → crop the image + mask to the
//! padded rect → run the tile function (production:
//! [`LamaInpainter::inpaint`], which scales the max side to 512
//! and black-pads to 512x512, ADR-0107 §2) → crop the result back
//! to the tile rect → accumulate the tile output into an f32
//! canvas with a cosine-feather weight, then finalize: the
//! normalized weighted mean inside the global mask, the original
//! pixels outside (bit-exact, the P2-045 composite rule).
//!
//! The context pad is load-bearing, not cosmetic: a tile whose
//! crop is entirely masked leaves the model nothing but black
//! padding to condition on, and it hallucinates (measured: the
//! flat-gradient 1024 fixture scores masked PSNR 6.06 dB with
//! no pad — the model invents a gradient ~100 levels off —
//! versus the 38 dB bar once the pad supplies real context).
//! The pad is clamped at the image edge.
//!
//! # Blend (ADR-0108 §2)
//!
//! The weight of a pixel in a tile is `ramp_x * ramp_y`, where
//! each ramp is 0 at the tile edge and rises to 1 over the blend
//! margin (32 px, from [`TileConfig`]) as
//! `0.5 * (1 - cos(pi * d / margin))` — see [`cosine_weight`].
//! A ramp applies on an edge only where a neighbouring tile
//! overlaps that edge (precomputed row/column intervals per
//! tile), so a pixel covered by exactly one tile keeps weight 1.
//! Contributions count only where the tile's mask is `>= 128`
//! (tile outputs are model pixels only inside their mask).
//! Complementary ramps sum to exactly 1
//! (`w(d) + w(margin - d) = 1`), so the normalized blend is
//! smooth across every seam — proven by the fake-function unit
//! test, which blends two constant tile outputs 100 → 200 with
//! max adjacent step `<= 3` and exact endpoints.
//!
//! # Memory (ADR-0108 §4)
//!
//! The accumulator covers only the union bbox of the plan's
//! tiles, not the whole image: 16 B/px (3x f32 colour + 1x f32
//! weight). [`TileEngineResult::peak_bytes`] is the estimate
//! `union_area * 16 + max_tile_area * 7 + 7_340_032` (the three
//! LaMa f32 512² tensors); it must fit under the cap
//! ([`DEFAULT_MAX_PEAK_BYTES`], the 1 GiB decode RSS ceiling)
//! or execution refuses with [`TileEngineError::MemoryBudgetExceeded`]
//! before any inference. The cap is an estimate-based guard, the
//! `budget.rs` philosophy — not a measured-RSS gate. A full-mask
//! 8000x8000 image needs a 1 GiB accumulator alone and is
//! refused (a known limit; P2-054 owns the per-job hard RSS
//! budget + PF-4005).
//!
//! # Coverage (ADR-0108 §3)
//!
//! A masked pixel with zero total weight — the mask extends
//! outside every tile, or a hand-made plan has overlap
//! `< 2 * blend_margin` — errors
//! [`TileEngineError::UncoveredMaskPixel`]. The engine never
//! silently leaves a watermark pixel inpainted by nothing.
//!
//! No production caller yet (the pipeline wires the tile engine
//! in Phase 3; the parse-only precedent) — the engine is proven
//! by the unit tests here and the integration test in
//! `tests/tile_engine.rs` (ONE test, ONE runtime — the P2-045 /
//! FLAKY-012 lesson: ort allows one environment per process).

use image::{imageops, GrayImage, Rgb, RgbImage};
use thiserror::Error;

use crate::budget::RSS_CEILING_BYTES;
use crate::inpaint::{InpaintError, LamaInpainter};
use crate::region::BoundingBox;
use crate::tiles::{Tile, TileConfig, TileError, TilePlan, DEFAULT_TILE_BLEND_MARGIN};

/// Default tile-engine memory cap in bytes (ADR-0108 §4): the
/// decode RSS ceiling (1 GiB, `budget.rs`) — the accumulator +
/// one tile's working set must fit under it.
pub const DEFAULT_MAX_PEAK_BYTES: u64 = RSS_CEILING_BYTES;

/// Bytes per pixel of the blend accumulator (ADR-0108 §4): three
/// f32 colour channels + one f32 weight channel.
pub const ACCUMULATOR_BYTES_PER_PIXEL: u64 = 16;

/// Bytes per pixel of a tile's crop + mask + result buffers
/// (RGB 3 B + mask 1 B + result 3 B).
pub const TILE_BUFFER_BYTES_PER_PIXEL: u64 = 7;

/// The LaMa f32 tensor working set per tile run (ADR-0108 §4):
/// image 3x512x512 + mask 1x512x512 + output 3x512x512 floats.
pub const TILE_TENSOR_BYTES: u64 = 7 * 512 * 512 * 4;

/// Default context pad in px (ADR-0108 §2): each tile is grown
/// by this much on every side (clamped at the image edge) before
/// inference, so the model sees real unmasked context around the
/// hole. Matches the planner's overlap (64 px, ADR-0084), so a
/// padded tile never reaches past one tile-step into neighbouring
/// territory.
pub const DEFAULT_CONTEXT_PAD: u32 = 64;

/// Failures of the tile engine.
#[derive(Debug, Error)]
pub enum TileEngineError {
    /// The tile plan itself is invalid (dims / tile outside the
    /// image).
    #[error("tile plan error: {0}")]
    Tile(#[from] TileError),
    /// A tile run failed.
    #[error("tile inpaint error: {0}")]
    Inpaint(#[from] InpaintError),
    /// The input image has a zero dimension.
    #[error("cannot tile an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The mask dimensions differ from the image dimensions.
    #[error("mask {0}x{1} does not match image {2}x{3}")]
    ShapeMismatch(u32, u32, u32, u32),
    /// The tile engine config breaks a structural invariant.
    #[error("invalid tile engine config: {0}")]
    InvalidConfig(String),
    /// A masked pixel is covered by no tile's mask — a
    /// planner/coverage bug; fail closed rather than leave a
    /// watermark pixel inpainted by nothing.
    #[error("masked pixel ({0},{1}) is covered by no tile")]
    UncoveredMaskPixel(u32, u32),
    /// The estimated peak exceeds the memory cap — refused before
    /// any inference.
    #[error("tile engine needs {needed} bytes, over the {budget} byte cap")]
    MemoryBudgetExceeded {
        /// Estimated peak bytes (accumulator + tile working set).
        needed: u64,
        /// The cap that was exceeded.
        budget: u64,
    },
}

/// Configuration for the tile engine (P2-046, ADR-0108).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileEngineConfig {
    /// Blend margin in px (default 32 — `TileConfig::blend_margin`,
    /// `PF_TILE_BLEND_MARGIN_PX`): the cosine ramp width at each
    /// tile edge that has an overlapping neighbour.
    pub blend_margin: u32,
    /// Context pad in px (default 64 — [`DEFAULT_CONTEXT_PAD`]):
    /// each tile is grown by this much on every side (clamped
    /// at the image edge) before inference, so the model sees
    /// real unmasked context around the hole.
    pub context_pad: u32,
    /// Memory cap in bytes (default 1 GiB —
    /// [`DEFAULT_MAX_PEAK_BYTES`]): the estimated peak
    /// ([`TileEngineResult::peak_bytes`]) must fit under it.
    pub max_peak_bytes: u64,
}

impl Default for TileEngineConfig {
    fn default() -> Self {
        Self {
            blend_margin: DEFAULT_TILE_BLEND_MARGIN,
            context_pad: DEFAULT_CONTEXT_PAD,
            max_peak_bytes: DEFAULT_MAX_PEAK_BYTES,
        }
    }
}

impl TileEngineConfig {
    /// Build from the tile config — the blend margin is the
    /// planner's (ADR-0084); the context pad and the memory cap
    /// keep their defaults (P2-054 owns the per-job cap knob).
    pub fn from_tile_config(config: &TileConfig) -> Self {
        Self {
            blend_margin: config.blend_margin,
            context_pad: DEFAULT_CONTEXT_PAD,
            max_peak_bytes: DEFAULT_MAX_PEAK_BYTES,
        }
    }

    /// Fail closed on a broken config. Nothing to check on the
    /// margin (0 means hard seams, coherent — the `tiles.rs`
    /// precedent); the cap must be `>= 1`.
    pub fn validate(&self) -> Result<(), TileEngineError> {
        if self.max_peak_bytes == 0 {
            return Err(TileEngineError::InvalidConfig(
                "max_peak_bytes must be >= 1".to_string(),
            ));
        }
        Ok(())
    }
}

/// The cosine feather ramp (ADR-0108 §2): 0 at the tile edge
/// (`distance` 0), 1.0 at `distance >= margin`, a smooth
/// `0.5 * (1 - cos(pi * d / margin))` rise between. A zero
/// margin means no feathering (weight 1 everywhere — hard
/// seams allowed, the `tiles.rs` precedent).
pub fn cosine_weight(distance: u32, margin: u32) -> f32 {
    if margin == 0 || distance >= margin {
        return 1.0;
    }
    let t = distance as f32 / margin as f32;
    0.5 * (1.0 - (std::f32::consts::PI * t).cos())
}

/// The process's peak RSS in bytes (Linux `VmHWM`), if readable.
/// The P2-046 golden test reports the real peak next to the
/// engine's estimated [`TileEngineResult::peak_bytes`]; `None`
/// off-Linux or when `/proc/self/status` is unreadable.
#[cfg(target_os = "linux")]
pub fn peak_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: u64 = rest.trim().trim_end_matches(" kB").parse().ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

/// Off-Linux there is no `/proc/self/status` to read.
#[cfg(not(target_os = "linux"))]
pub fn peak_rss_bytes() -> Option<u64> {
    None
}

/// The result of one tiled inpainting run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileEngineResult {
    /// The composited image at the original size — blended model
    /// pixels inside the mask, original pixels outside (bit-exact).
    pub image: RgbImage,
    /// Tiles actually run (== the plan's tile count).
    pub tiles_run: usize,
    /// Estimated peak bytes (ADR-0108 §4): the accumulator +
    /// one tile's working set. Always `<=` the configured cap.
    pub peak_bytes: u64,
}

/// Merge half-open intervals on one axis (sort + merge
/// overlapping or touching ones).
fn merge_intervals(mut intervals: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    intervals.retain(|(a, b)| b > a);
    intervals.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (a, b) in intervals {
        if let Some(last) = out.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        out.push((a, b));
    }
    out
}

/// Whether `v` lies in any of the half-open intervals.
fn contains(intervals: &[(u32, u32)], v: u32) -> bool {
    intervals.iter().any(|(a, b)| v >= *a && v < *b)
}

/// The half-open overlap of two intervals on one axis, if any.
fn axis_overlap(a0: u32, a1: u32, b0: u32, b1: u32) -> Option<(u32, u32)> {
    let lo = a0.max(b0);
    let hi = a1.min(b1);
    if hi > lo {
        Some((lo, hi))
    } else {
        None
    }
}

/// One tile's blend window: the tile plus, per edge, the
/// intervals along that edge where a neighbouring tile overlaps
/// it — the ramp applies only there (ADR-0108 §2).
struct TileWindow {
    /// The tile this window belongs to.
    tile: Tile,
    /// Y-intervals where a tile extending left of this tile's
    /// left edge overlaps it.
    left_rows: Vec<(u32, u32)>,
    /// Y-intervals where a tile extending right of this tile's
    /// right edge overlaps it.
    right_rows: Vec<(u32, u32)>,
    /// X-intervals where a tile extending above this tile's top
    /// edge overlaps it.
    top_cols: Vec<(u32, u32)>,
    /// X-intervals where a tile extending below this tile's
    /// bottom edge overlaps it.
    bottom_cols: Vec<(u32, u32)>,
}

impl TileWindow {
    /// The blend weight of pixel `(x, y)` in this tile: the
    /// product of the x-ramp and the y-ramp, each the cosine
    /// ramp from the nearest applicable edge (1.0 where no edge
    /// applies).
    fn weight(&self, x: u32, y: u32, margin: u32) -> f32 {
        let mut x_dist: Option<u32> = None;
        if contains(&self.left_rows, y) {
            x_dist = Some(x - self.tile.x);
        }
        if contains(&self.right_rows, y) {
            let dist = self.tile.x + self.tile.width - 1 - x;
            x_dist = Some(match x_dist {
                Some(d) => d.min(dist),
                None => dist,
            });
        }
        let fx = match x_dist {
            Some(d) => cosine_weight(d, margin),
            None => 1.0,
        };
        let mut y_dist: Option<u32> = None;
        if contains(&self.top_cols, x) {
            y_dist = Some(y - self.tile.y);
        }
        if contains(&self.bottom_cols, x) {
            let dist = self.tile.y + self.tile.height - 1 - y;
            y_dist = Some(match y_dist {
                Some(d) => d.min(dist),
                None => dist,
            });
        }
        let fy = match y_dist {
            Some(d) => cosine_weight(d, margin),
            None => 1.0,
        };
        fx * fy
    }
}

/// Precompute every tile's blend window from the plan: for each
/// tile pair, the intervals where the neighbour overlaps the
/// tile's edge.
fn tile_windows(plan: &TilePlan) -> Vec<TileWindow> {
    let mut windows = Vec::with_capacity(plan.tiles.len());
    for (i, tile) in plan.tiles.iter().enumerate() {
        let (tx0, ty0) = (tile.x, tile.y);
        let (tx1, ty1) = (tile.x + tile.width, tile.y + tile.height);
        let mut left = Vec::new();
        let mut right = Vec::new();
        let mut top = Vec::new();
        let mut bottom = Vec::new();
        for (j, other) in plan.tiles.iter().enumerate() {
            if i == j {
                continue;
            }
            let (ox0, oy0) = (other.x, other.y);
            let (ox1, oy1) = (other.x + other.width, other.y + other.height);
            // Left edge: the neighbour starts left of it and
            // extends past it.
            if ox0 < tx0 && ox1 > tx0 {
                if let Some(iv) = axis_overlap(ty0, ty1, oy0, oy1) {
                    left.push(iv);
                }
            }
            // Right edge: the neighbour ends right of it and
            // starts before it.
            if ox1 > tx1 && ox0 < tx1 {
                if let Some(iv) = axis_overlap(ty0, ty1, oy0, oy1) {
                    right.push(iv);
                }
            }
            // Top edge.
            if oy0 < ty0 && oy1 > ty0 {
                if let Some(iv) = axis_overlap(tx0, tx1, ox0, ox1) {
                    top.push(iv);
                }
            }
            // Bottom edge.
            if oy1 > ty1 && oy0 < ty1 {
                if let Some(iv) = axis_overlap(tx0, tx1, ox0, ox1) {
                    bottom.push(iv);
                }
            }
        }
        windows.push(TileWindow {
            tile: *tile,
            left_rows: merge_intervals(left),
            right_rows: merge_intervals(right),
            top_cols: merge_intervals(top),
            bottom_cols: merge_intervals(bottom),
        });
    }
    windows
}

/// Execute a tile plan: pad each tile with surrounding context,
/// run it through `run_tile`, crop the result back to the tile
/// rect, and blend the tile outputs back with the cosine feather
/// (ADR-0108 §2). The tile function returns the tile's inpainted
/// image at the PADDED tile's size (model pixels inside the tile
/// mask, original pixels outside — the `LamaInpainter`
/// contract); only the masked part of each tile output
/// contributes to the blend. The result is bit-exact outside
/// the global mask by construction.
///
/// Deterministic: the same image, mask, plan and config always
/// yield the same output (FR-D-06) — the plan order is fixed
/// and the accumulation order follows it.
pub fn execute_tile_plan(
    image: &RgbImage,
    mask: &GrayImage,
    plan: &TilePlan,
    config: &TileEngineConfig,
    run_tile: impl Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError>,
) -> Result<TileEngineResult, TileEngineError> {
    config.validate()?;
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err(TileEngineError::EmptyImage(width, height));
    }
    if mask.dimensions() != (width, height) {
        return Err(TileEngineError::ShapeMismatch(
            mask.width(),
            mask.height(),
            width,
            height,
        ));
    }
    if plan.image_width != width || plan.image_height != height {
        return Err(TileEngineError::Tile(TileError::InvalidDims(
            plan.image_width,
            plan.image_height,
        )));
    }
    // The planner guarantees tiles are inside the image; the
    // engine never trusts its caller (the `tiles.rs` precedent).
    for tile in &plan.tiles {
        if tile.width == 0
            || tile.height == 0
            || u64::from(tile.x) + u64::from(tile.width) > u64::from(width)
            || u64::from(tile.y) + u64::from(tile.height) > u64::from(height)
        {
            return Err(TileEngineError::Tile(TileError::BboxOutsideImage(
                BoundingBox {
                    x: tile.x,
                    y: tile.y,
                    width: tile.width,
                    height: tile.height,
                },
                width,
                height,
            )));
        }
    }
    if plan.tiles.is_empty() {
        return Ok(TileEngineResult {
            image: image.clone(),
            tiles_run: 0,
            peak_bytes: 0,
        });
    }
    // Union bbox of the tiles: the accumulator covers only it.
    // The tile working set is sized on the PADDED tile (the
    // context pad grows each tile before inference, ADR-0108
    // §2), worst case `tile_size + 2 * context_pad` per side.
    let (mut ux0, mut uy0, mut ux1, mut uy1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    let mut max_tile_area: u64 = 0;
    for tile in &plan.tiles {
        ux0 = ux0.min(tile.x);
        uy0 = uy0.min(tile.y);
        ux1 = ux1.max(tile.x + tile.width);
        uy1 = uy1.max(tile.y + tile.height);
        let padded_w = (u64::from(tile.x + tile.width) + u64::from(config.context_pad))
            .min(u64::from(width))
            - u64::from(tile.x.saturating_sub(config.context_pad));
        let padded_h = (u64::from(tile.y + tile.height) + u64::from(config.context_pad))
            .min(u64::from(height))
            - u64::from(tile.y.saturating_sub(config.context_pad));
        max_tile_area = max_tile_area.max(padded_w * padded_h);
    }
    let union_w = ux1 - ux0;
    let union_h = uy1 - uy0;
    let union_area = u64::from(union_w) * u64::from(union_h);
    let peak_bytes = union_area * ACCUMULATOR_BYTES_PER_PIXEL
        + max_tile_area * TILE_BUFFER_BYTES_PER_PIXEL
        + TILE_TENSOR_BYTES;
    if peak_bytes > config.max_peak_bytes {
        return Err(TileEngineError::MemoryBudgetExceeded {
            needed: peak_bytes,
            budget: config.max_peak_bytes,
        });
    }
    let windows = tile_windows(plan);
    // Accumulators over the union bbox: 3x f32 colour + 1x f32
    // weight per pixel.
    let n = union_area as usize;
    let mut acc = vec![0.0f32; 3 * n];
    let mut wsum = vec![0.0f32; n];
    for (window, tile) in windows.iter().zip(plan.tiles.iter()) {
        // Pad the tile with surrounding context (clamped at the
        // image edge) so the model sees real unmasked pixels
        // around the hole (ADR-0108 §2), run it, then crop the
        // result back to the tile rect.
        let pad_x0 = tile.x.saturating_sub(config.context_pad);
        let pad_y0 = tile.y.saturating_sub(config.context_pad);
        let pad_x1 = (u64::from(tile.x) + u64::from(tile.width) + u64::from(config.context_pad))
            .min(u64::from(width)) as u32;
        let pad_y1 = (u64::from(tile.y) + u64::from(tile.height) + u64::from(config.context_pad))
            .min(u64::from(height)) as u32;
        let (pad_w, pad_h) = (pad_x1 - pad_x0, pad_y1 - pad_y0);
        let padded_image = imageops::crop_imm(image, pad_x0, pad_y0, pad_w, pad_h).to_image();
        let padded_mask = imageops::crop_imm(mask, pad_x0, pad_y0, pad_w, pad_h).to_image();
        let padded_out = run_tile(&padded_image, &padded_mask)?;
        if padded_out.dimensions() != (pad_w, pad_h) {
            return Err(TileEngineError::Inpaint(InpaintError::ShapeMismatch(
                padded_out.width(),
                padded_out.height(),
                pad_w,
                pad_h,
            )));
        }
        let out = imageops::crop_imm(
            &padded_out,
            tile.x - pad_x0,
            tile.y - pad_y0,
            tile.width,
            tile.height,
        )
        .to_image();
        let tile_mask =
            imageops::crop_imm(mask, tile.x, tile.y, tile.width, tile.height).to_image();
        for ty in 0..tile.height {
            for tx in 0..tile.width {
                if tile_mask.get_pixel(tx, ty)[0] < 128 {
                    continue;
                }
                let w = window.weight(tile.x + tx, tile.y + ty, config.blend_margin);
                if w <= 0.0 {
                    continue;
                }
                let idx = ((tile.y + ty - uy0) as usize * union_w as usize)
                    + (tile.x + tx - ux0) as usize;
                let px = out.get_pixel(tx, ty);
                for c in 0..3 {
                    acc[3 * idx + c] += w * px[c] as f32;
                }
                wsum[idx] += w;
            }
        }
    }
    // Finalize: masked pixels take the normalized blend,
    // unmasked pixels copy the original. A masked pixel with
    // zero total weight is a coverage bug — fail closed.
    let mut result = RgbImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            if mask.get_pixel(x, y)[0] >= 128 {
                if x < ux0 || x >= ux1 || y < uy0 || y >= uy1 {
                    return Err(TileEngineError::UncoveredMaskPixel(x, y));
                }
                let idx = ((y - uy0) as usize * union_w as usize) + (x - ux0) as usize;
                let w = wsum[idx];
                if w <= 0.0 {
                    return Err(TileEngineError::UncoveredMaskPixel(x, y));
                }
                let mut px = [0u8; 3];
                for c in 0..3 {
                    px[c] = (acc[3 * idx + c] / w).clamp(0.0, 255.0).round() as u8;
                }
                result.put_pixel(x, y, Rgb(px));
            } else {
                result.put_pixel(x, y, *image.get_pixel(x, y));
            }
        }
    }
    Ok(TileEngineResult {
        image: result,
        tiles_run: plan.tiles.len(),
        peak_bytes,
    })
}

/// The tile engine over the LaMa inpainter: the production API
/// for [`execute_tile_plan`] (Phase 3 wires it into the
/// pipeline; no production caller yet).
pub struct TileEngine<'a> {
    inpainter: &'a LamaInpainter,
    config: TileEngineConfig,
}

impl<'a> TileEngine<'a> {
    /// Build over an already-initialized inpainter (the P2-033 /
    /// P2-045 shape).
    pub fn new(
        inpainter: &'a LamaInpainter,
        config: TileEngineConfig,
    ) -> Result<Self, TileEngineError> {
        config.validate()?;
        Ok(Self { inpainter, config })
    }

    /// The config this engine runs with.
    pub fn config(&self) -> TileEngineConfig {
        self.config
    }

    /// Inpaint the masked region of one RGB image through the
    /// tile plan: `mask >= 128` means remove. Returns the
    /// composited image at the original size.
    pub fn inpaint(
        &self,
        image: &RgbImage,
        mask: &GrayImage,
        plan: &TilePlan,
    ) -> Result<TileEngineResult, TileEngineError> {
        execute_tile_plan(image, mask, plan, &self.config, |tile, tile_mask| {
            self.inpainter.inpaint(tile, tile_mask)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::BoundingBox;
    use crate::tiles::plan_tiles;
    use image::{GrayImage, Luma, Rgb, RgbImage};

    fn bbox(x: u32, y: u32, width: u32, height: u32) -> BoundingBox {
        BoundingBox {
            x,
            y,
            width,
            height,
        }
    }

    fn cfg() -> TileEngineConfig {
        TileEngineConfig::default()
    }

    /// A fake tile function: every tile comes back a solid
    /// colour, whatever it held.
    fn solid_tile(
        fill: [u8; 3],
    ) -> impl Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError> {
        move |tile: &RgbImage, _mask: &GrayImage| {
            Ok(RgbImage::from_pixel(tile.width(), tile.height(), Rgb(fill)))
        }
    }

    /// A fake tile function: every tile comes back filled with
    /// its own centre pixel — so the fill follows the tile's
    /// position in the image, deterministically.
    fn centre_fill_tile() -> impl Fn(&RgbImage, &GrayImage) -> Result<RgbImage, InpaintError> {
        move |tile: &RgbImage, _mask: &GrayImage| {
            let (w, h) = tile.dimensions();
            let centre = *tile.get_pixel(w / 2, h / 2);
            Ok(RgbImage::from_pixel(w, h, centre))
        }
    }

    #[test]
    fn cosine_weight_values() {
        assert_eq!(cosine_weight(0, 32), 0.0);
        assert_eq!(cosine_weight(32, 32), 1.0);
        assert_eq!(cosine_weight(64, 32), 1.0);
        // Halfway up the ramp: 0.5 * (1 - cos(pi/2)) = 0.5.
        assert!((cosine_weight(16, 32) - 0.5).abs() < 1e-6);
        // A zero margin means no feathering (weight 1).
        assert_eq!(cosine_weight(0, 0), 1.0);
        assert_eq!(cosine_weight(5, 0), 1.0);
        // Monotone on the ramp.
        let mut prev = 0.0f32;
        for d in 0..=32 {
            let w = cosine_weight(d, 32);
            assert!(w >= prev, "ramp must not fall at d={d}");
            prev = w;
        }
    }

    #[test]
    fn cosine_weight_ramps_are_complementary() {
        // w(d) + w(margin - d) == 1 exactly (up to float error):
        // two abutting tiles' ramps always sum to a flat 1.
        for margin in [1, 2, 8, 32, 64] {
            for d in 0..=margin {
                let sum = cosine_weight(d, margin) + cosine_weight(margin - d, margin);
                assert!((sum - 1.0).abs() < 1e-6, "margin {margin} d {d}: {sum}");
            }
        }
    }

    #[test]
    fn config_defaults_and_validation() {
        let c = TileEngineConfig::default();
        assert_eq!(c.blend_margin, DEFAULT_TILE_BLEND_MARGIN);
        assert_eq!(c.context_pad, DEFAULT_CONTEXT_PAD);
        assert_eq!(c.max_peak_bytes, DEFAULT_MAX_PEAK_BYTES);
        assert_eq!(c.max_peak_bytes, RSS_CEILING_BYTES);
        assert!(c.validate().is_ok());
        // The margin comes from the tile config; the pad and the
        // cap keep their defaults.
        let tile_cfg = TileConfig {
            blend_margin: 16,
            ..TileConfig::default()
        };
        let from = TileEngineConfig::from_tile_config(&tile_cfg);
        assert_eq!(from.blend_margin, 16);
        assert_eq!(from.context_pad, DEFAULT_CONTEXT_PAD);
        assert_eq!(from.max_peak_bytes, DEFAULT_MAX_PEAK_BYTES);
        // A zero cap refuses everything.
        let bad = TileEngineConfig {
            max_peak_bytes: 0,
            ..c
        };
        assert!(matches!(
            bad.validate(),
            Err(TileEngineError::InvalidConfig(_))
        ));
    }

    #[test]
    fn empty_plan_returns_original() {
        let image = RgbImage::from_pixel(512, 512, Rgb([200, 200, 200]));
        let mask = GrayImage::new(512, 512);
        let plan = plan_tiles(512, 512, &[], &TileConfig::default()).unwrap();
        let out = execute_tile_plan(&image, &mask, &plan, &cfg(), solid_tile([7, 7, 7]))
            .expect("empty plan must run");
        assert_eq!(out.image, image);
        assert_eq!(out.tiles_run, 0);
        assert_eq!(out.peak_bytes, 0);
    }

    #[test]
    fn single_tile_matches_direct_run() {
        let image = RgbImage::from_pixel(256, 256, Rgb([50, 50, 50]));
        let mut mask = GrayImage::new(256, 256);
        for y in 100..110 {
            for x in 100..110 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        let plan = plan_tiles(256, 256, &[bbox(0, 0, 256, 256)], &TileConfig::default()).unwrap();
        assert_eq!(plan.tiles.len(), 1);
        let out = execute_tile_plan(&image, &mask, &plan, &cfg(), solid_tile([77, 77, 77]))
            .expect("single tile must run");
        assert_eq!(out.tiles_run, 1);
        // Inside the mask: the tile output.
        assert_eq!(*out.image.get_pixel(100, 100), Rgb([77, 77, 77]));
        assert_eq!(*out.image.get_pixel(109, 109), Rgb([77, 77, 77]));
        // Outside the mask: the original, bit-exact.
        assert_eq!(*out.image.get_pixel(0, 0), Rgb([50, 50, 50]));
        assert_eq!(*out.image.get_pixel(99, 100), Rgb([50, 50, 50]));
        assert_eq!(*out.image.get_pixel(110, 100), Rgb([50, 50, 50]));
        // Peak: 256x256 accumulator + one 256x256 tile + tensors.
        let expected = 256u64 * 256 * ACCUMULATOR_BYTES_PER_PIXEL
            + 256u64 * 256 * TILE_BUFFER_BYTES_PER_PIXEL
            + TILE_TENSOR_BYTES;
        assert_eq!(out.peak_bytes, expected);
    }

    #[test]
    fn two_tile_cosine_ramp_is_smooth() {
        // 960x64, left half grey 100, right half grey 200; the
        // centre-fill fake returns 100 for the left tile and 200
        // for the right one. The overlap [448, 512) must blend
        // 100 -> 200 on a smooth cosine ramp, no hard step.
        let mut image = RgbImage::new(960, 64);
        for y in 0..64 {
            for x in 0..960 {
                let v = if x < 480 { 100u8 } else { 200u8 };
                image.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let mask = GrayImage::from_pixel(960, 64, Luma([255]));
        let tile_cfg = TileConfig {
            tile_size: 512,
            overlap: 64,
            blend_margin: 32,
        };
        let plan = plan_tiles(960, 64, &[bbox(0, 0, 960, 64)], &tile_cfg).unwrap();
        assert_eq!(plan.tiles.len(), 2);
        let out = execute_tile_plan(&image, &mask, &plan, &cfg(), centre_fill_tile()).expect("run");
        assert_eq!(out.tiles_run, 2);
        let row = 32;
        // Outside the overlap: exact tile values.
        assert_eq!(*out.image.get_pixel(0, row), Rgb([100, 100, 100]));
        assert_eq!(*out.image.get_pixel(447, row), Rgb([100, 100, 100]));
        assert_eq!(*out.image.get_pixel(512, row), Rgb([200, 200, 200]));
        assert_eq!(*out.image.get_pixel(959, row), Rgb([200, 200, 200]));
        // Exact endpoints of the ramp: at x=448 the right tile's
        // weight is 0 (it contributes nothing yet); at x=511 the
        // left tile's weight is 0.
        assert_eq!(*out.image.get_pixel(448, row), Rgb([100, 100, 100]));
        assert_eq!(*out.image.get_pixel(511, row), Rgb([200, 200, 200]));
        // Midpoint of the ramp: ~150.
        for x in [479, 480] {
            let v = out.image.get_pixel(x, row)[0];
            assert!(
                (148..=152).contains(&v),
                "ramp midpoint at x={x} must be ~150, got {v}"
            );
        }
        // No hard step anywhere in the overlap: a hard switch
        // would step 100 in one pixel; the cosine ramp steps at
        // most ~3 per pixel on a 100-level difference.
        let mut max_step = 0u8;
        for x in 449..512 {
            let a = out.image.get_pixel(x - 1, row)[0] as i32;
            let b = out.image.get_pixel(x, row)[0] as i32;
            max_step = max_step.max((b - a).unsigned_abs() as u8);
        }
        assert!(
            max_step <= 3,
            "max adjacent step in the overlap must be <= 3, got {max_step}"
        );
        // The ramp is the same on every row (uniform input).
        for y in [0, 63] {
            assert_eq!(*out.image.get_pixel(479, y), *out.image.get_pixel(479, row));
        }
    }

    #[test]
    fn uncovered_mask_pixel_errors() {
        // The mask has a pixel at (400, 400); the plan covers
        // only the (0, 0, 100, 100) corner — fail closed.
        let image = RgbImage::from_pixel(512, 512, Rgb([200, 200, 200]));
        let mut mask = GrayImage::new(512, 512);
        mask.put_pixel(400, 400, Luma([255]));
        let plan = plan_tiles(512, 512, &[bbox(0, 0, 100, 100)], &TileConfig::default()).unwrap();
        let err = execute_tile_plan(&image, &mask, &plan, &cfg(), solid_tile([7, 7, 7]))
            .expect_err("uncovered mask pixel must fail");
        assert!(
            matches!(err, TileEngineError::UncoveredMaskPixel(400, 400)),
            "{err:?}"
        );
    }

    #[test]
    fn memory_cap_refused() {
        let image = RgbImage::from_pixel(960, 64, Rgb([100, 100, 100]));
        let mask = GrayImage::from_pixel(960, 64, Luma([255]));
        let tile_cfg = TileConfig {
            tile_size: 512,
            overlap: 64,
            blend_margin: 32,
        };
        let plan = plan_tiles(960, 64, &[bbox(0, 0, 960, 64)], &tile_cfg).unwrap();
        // The real peak for this plan is 8_581_120 bytes (the
        // padded tiles are 576x64); a 1 KiB cap refuses it before
        // any tile runs.
        let tiny = TileEngineConfig {
            max_peak_bytes: 1024,
            ..cfg()
        };
        let err = execute_tile_plan(&image, &mask, &plan, &tiny, solid_tile([7, 7, 7]))
            .expect_err("tiny cap must refuse");
        assert!(
            matches!(
                err,
                TileEngineError::MemoryBudgetExceeded {
                    needed: 8_581_120,
                    budget: 1024
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn peak_bytes_formula() {
        // 960x64 union, max PADDED tile 576x64 (the 64 px context
        // pad): 960*64*16 + 576*64*7 + the LaMa tensor set.
        let image = RgbImage::from_pixel(960, 64, Rgb([100, 100, 100]));
        let mask = GrayImage::from_pixel(960, 64, Luma([255]));
        let tile_cfg = TileConfig {
            tile_size: 512,
            overlap: 64,
            blend_margin: 32,
        };
        let plan = plan_tiles(960, 64, &[bbox(0, 0, 960, 64)], &tile_cfg).unwrap();
        let out =
            execute_tile_plan(&image, &mask, &plan, &cfg(), solid_tile([7, 7, 7])).expect("run");
        assert_eq!(out.peak_bytes, 8_581_120);
        assert!(out.peak_bytes < DEFAULT_MAX_PEAK_BYTES);
    }

    #[test]
    fn run_twice_is_deterministic() {
        let mut image = RgbImage::new(960, 64);
        for y in 0..64 {
            for x in 0..960 {
                let v = if x < 480 { 100u8 } else { 200u8 };
                image.put_pixel(x, y, Rgb([v, v, v]));
            }
        }
        let mask = GrayImage::from_pixel(960, 64, Luma([255]));
        let tile_cfg = TileConfig {
            tile_size: 512,
            overlap: 64,
            blend_margin: 32,
        };
        let plan = plan_tiles(960, 64, &[bbox(0, 0, 960, 64)], &tile_cfg).unwrap();
        let first =
            execute_tile_plan(&image, &mask, &plan, &cfg(), centre_fill_tile()).expect("run 1");
        let second =
            execute_tile_plan(&image, &mask, &plan, &cfg(), centre_fill_tile()).expect("run 2");
        assert_eq!(first, second);
    }

    #[test]
    fn plan_dims_mismatch_errors() {
        let image = RgbImage::from_pixel(512, 512, Rgb([200, 200, 200]));
        let mask = GrayImage::new(512, 512);
        // A plan for an 800x600 image run against a 512x512 one.
        let plan = plan_tiles(800, 600, &[bbox(0, 0, 100, 100)], &TileConfig::default()).unwrap();
        let err = execute_tile_plan(&image, &mask, &plan, &cfg(), solid_tile([7, 7, 7]))
            .expect_err("dims mismatch must fail");
        assert!(
            matches!(err, TileEngineError::Tile(TileError::InvalidDims(800, 600))),
            "{err:?}"
        );
    }

    #[test]
    fn tile_outside_image_errors() {
        let image = RgbImage::from_pixel(512, 512, Rgb([200, 200, 200]));
        let mask = GrayImage::new(512, 512);
        // A hand-made plan with a tile past the right edge.
        let plan = TilePlan {
            image_width: 512,
            image_height: 512,
            tiles: vec![Tile {
                x: 500,
                y: 0,
                width: 100,
                height: 100,
            }],
        };
        let err = execute_tile_plan(&image, &mask, &plan, &cfg(), solid_tile([7, 7, 7]))
            .expect_err("tile outside the image must fail");
        assert!(
            matches!(
                err,
                TileEngineError::Tile(TileError::BboxOutsideImage(_, 512, 512))
            ),
            "{err:?}"
        );
    }

    #[test]
    fn fake_tile_fn_error_propagates() {
        let image = RgbImage::from_pixel(256, 256, Rgb([50, 50, 50]));
        let mask = GrayImage::from_pixel(256, 256, Luma([255]));
        let plan = plan_tiles(256, 256, &[bbox(0, 0, 256, 256)], &TileConfig::default()).unwrap();
        let failing = |_tile: &RgbImage, _mask: &GrayImage| Err(InpaintError::EmptyImage(0, 0));
        let err = execute_tile_plan(&image, &mask, &plan, &cfg(), failing)
            .expect_err("tile fn error must propagate");
        assert!(
            matches!(
                err,
                TileEngineError::Inpaint(InpaintError::EmptyImage(0, 0))
            ),
            "{err:?}"
        );
    }
}
